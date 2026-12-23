//! MQTT-only host adapter; no database dependency or hidden Application.
#![forbid(unsafe_code)]
use datahub_app::{
    Composition, Demand, Endpoint, Result,
    cas_auth::{CasJwksVerifier, CasRuntimeAuth, CasWorkloadTokenClient, WorkloadCredential},
    invalid,
};
use datahub_config::{Config, MQTT_AUTH_EXECUTE_SCOPE, Mode, PlatformRuntime, read_document};
use datahub_web::WebContribution;
use modorch::{ComponentRef, FailurePolicy};
use modorch_mqtt::{
    AdminControlConfig, MAX_MQTT_TOML_BYTES, MqttBrokerBundle, MqttBrokerConfig,
    MqttRegisteredComponents, MqttTomlConfig,
};
use std::sync::Arc;

pub mod auth;
mod web;

pub struct Plan {
    config: MqttBrokerConfig,
    web_bridge: Option<(u64, Arc<()>)>,
    registry: Option<Arc<auth::TenantMqttRegistry>>,
}
impl Plan {
    pub fn load(host: &Config) -> Result<Self> {
        Self::load_with_platform(host, None)
    }

    pub fn load_with_platform(host: &Config, platform: Option<&PlatformRuntime>) -> Result<Self> {
        let cas_auth = match (host.mode, platform) {
            (Mode::Integrated, Some(rt)) => Some(build_cas_auth(rt)?),
            _ => None,
        };
        Self::load_with_platform_and_auth(host, platform, cas_auth)
    }

    pub fn load_with_platform_and_auth(
        host: &Config,
        platform: Option<&PlatformRuntime>,
        cas_auth: Option<CasRuntimeAuth>,
    ) -> Result<Self> {
        let reference = host
            .mqtt
            .as_ref()
            .ok_or_else(|| invalid("missing MQTT configuration reference"))?;
        let path = reference.config_file.canonicalize()?;
        let base = path
            .parent()
            .ok_or_else(|| invalid("MQTT configuration has no parent"))?;
        let document = read_document(&path, MAX_MQTT_TOML_BYTES)?;
        let parsed = MqttTomlConfig::parse(&document, base, None)?;
        let mut config = parsed
            .into_core_config()
            .ok_or_else(|| invalid("this service requires enabled MQTT Core"))?;
        if config.storage.is_some() || config.admin.is_some() {
            return Err(invalid(
                "host MQTT profile manages storage and admin internally",
            ));
        }
        let registry = match host.mode {
            Mode::Integrated => {
                let rt = platform.ok_or_else(|| {
                    invalid("integrated mode requires validated platform runtime")
                })?;
                if config.anonymous_access {
                    return Err(invalid(
                        "integrated MQTT profile requires anonymous_access = false",
                    ));
                }
                match &config.auth {
                    Some(auth_cfg) if auth_cfg.component == auth::AUTH_COMPONENT_ID => {}
                    _ => {
                        return Err(invalid(
                            "integrated MQTT profile requires [mqtt.auth] enabled = true and component = \"platform-mqtt-auth\"",
                        ));
                    }
                }
                config.verified_identity_properties = true;
                config.verified_identity_property_names =
                    modorch_mqtt::VerifiedIdentityPropertyNames {
                        prefix: "x-magic-verified-".into(),
                        client_protocol: "x-magic-client-protocol".into(),
                    };
                let auth = cas_auth
                    .ok_or_else(|| invalid("integrated MQTT profile requires CAS JWKS verifier"))?;
                config.validate()?;
                Some(Arc::new(auth::TenantMqttRegistry::load(rt.clone(), auth)?))
            }
            Mode::Standalone => {
                if (!config.listener.ip().is_loopback()
                    && !config.allow_public_listener_without_tls
                    && (config.tls.is_none() || config.anonymous_access))
                    || (!config.anonymous_access && config.auth.is_none())
                {
                    return Err(invalid(
                        "standalone MQTT profile requires anonymous loopback/allowed-public access or configured auth+tls",
                    ));
                }
                None
            }
        };
        Ok(Self {
            config,
            web_bridge: None,
            registry,
        })
    }
    pub fn config(&self) -> &MqttBrokerConfig {
        &self.config
    }
    pub fn enable_web_admin(&mut self) -> WebContribution {
        let mut next_id = 2000u64;
        let mut alloc_id = || {
            while self.config.control_subscription_ids.contains(&next_id) {
                next_id += 1;
            }
            let id = next_id;
            next_id += 1;
            id
        };
        let admin_sub_id = alloc_id();
        let bridge_sub_id = alloc_id();
        self.config.admin = Some(AdminControlConfig {
            subscription_id: admin_sub_id,
            allowed_sources: vec![ComponentRef::module(web::BRIDGE_COMPONENT_ID)],
        });
        let capability = Arc::new(());
        self.web_bridge = Some((bridge_sub_id, Arc::clone(&capability)));
        let registry = self.registry.clone();
        let memory_budget_bytes = self.config.memory_budget_bytes;
        WebContribution {
            service: "mqtt",
            requires: vec![],
            slot: None,
            builder: Some(Arc::new(move |ctx| {
                web::router(
                    Arc::clone(&capability),
                    ctx.event_hub.external(),
                    registry.clone(),
                    memory_budget_bytes,
                )
            })),
            wrapper: None,
        }
    }
    pub fn register(self, composition: &mut Composition) -> Result<Arc<MqttRegisteredComponents>> {
        let extra_ws = if self
            .config
            .websocket
            .as_ref()
            .and_then(|w| w.listener)
            .is_some()
        {
            1usize
        } else {
            0usize
        };
        let extra_auth = if self.registry.is_some() {
            32usize
        } else {
            0usize
        };
        let tasks = self
            .config
            .max_connections
            .checked_add(2 + extra_ws + extra_auth)
            .ok_or_else(|| invalid("MQTT task demand overflow"))?;
        composition.require(Demand {
            tasks,
            timers: 1,
            owner_tasks: tasks,
            ..Default::default()
        })?;
        composition.endpoint("mqtt", self.config.listener);
        if let Some(ws_addr) = self.config.websocket.as_ref().and_then(|w| w.listener) {
            composition.endpoint("mqtt-ws", ws_addr);
        }
        if let Some(registry) = self.registry {
            composition
                .builder()
                .register_module(auth::PlatformAuthModuleFactory::new(registry))?;
            composition.enable_module(auth::AUTH_COMPONENT_ID);
        }
        let broker_name = self.config.name.clone();
        let registered = Arc::new(
            MqttBrokerBundle::new(self.config)
                .with_failure_policy(FailurePolicy::FailFast)
                .register(composition.builder())?,
        );
        for id in registered.module_ids() {
            composition.enable_module(id);
        }
        if let Some((bridge_sub_id, capability)) = self.web_bridge {
            composition
                .builder()
                .register_module(web::BridgeModuleFactory::new(
                    broker_name,
                    bridge_sub_id,
                    capability,
                ))?;
            composition.enable_module(web::BRIDGE_COMPONENT_ID);
        }
        let observed = registered.clone();
        composition.observe(move |app| {
            if !app.health().ready || !observed.handle().status().active {
                return Err(invalid("MQTT not Ready"));
            }
            let address = observed
                .handle()
                .local_addr()
                .ok_or_else(|| invalid("MQTT active address missing"))?;
            let mut endpoints = vec![Endpoint {
                protocol: "mqtt",
                address,
            }];
            if let Some(ws_address) = observed.handle().websocket_addr() {
                endpoints.push(Endpoint {
                    protocol: "mqtt-ws",
                    address: ws_address,
                });
            }
            Ok(endpoints)
        });
        Ok(registered)
    }
}

pub fn build_cas_auth(rt: &PlatformRuntime) -> Result<CasRuntimeAuth> {
    let verifier = Arc::new(CasJwksVerifier::new(
        rt.cas_jwks_url.clone(),
        rt.oauth_issuer.clone(),
        rt.default_namespace.clone(),
        vec![rt.gateway_audience.clone(), rt.resource_audience.clone()],
    )?);
    let gateway_token_client = match &rt.workload_auth_secret_dir {
        Some(dir) => {
            let cred = WorkloadCredential::load_from_path(dir)?;
            Some(Arc::new(CasWorkloadTokenClient::new(
                rt.cas_token_url.clone(),
                cred,
                rt.default_namespace.clone(),
                MQTT_AUTH_EXECUTE_SCOPE.to_owned(),
            )?))
        }
        None => None,
    };
    Ok(CasRuntimeAuth {
        verifier,
        gateway_token_client,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn container_integrated_mqtt_profile_validates_non_loopback_listeners() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../config/container/integrated/mqtt.toml")
            .canonicalize()
            .unwrap();
        let document = read_document(&path, MAX_MQTT_TOML_BYTES).unwrap();
        let parsed = MqttTomlConfig::parse(&document, path.parent().unwrap(), None).unwrap();
        let config = parsed.into_core_config().expect("enabled MQTT Core");
        assert!(config.validate().is_ok());
        assert!(!config.anonymous_access);
        assert!(config.allow_public_listener_without_tls);
        assert_eq!(
            config.auth.as_ref().map(|a| a.component.as_str()),
            Some(auth::AUTH_COMPONENT_ID)
        );
        assert_eq!(config.listener, "0.0.0.0:1883".parse().unwrap());
        assert_eq!(
            config.websocket.as_ref().and_then(|w| w.listener),
            Some("0.0.0.0:8083".parse().unwrap())
        );
    }
}
