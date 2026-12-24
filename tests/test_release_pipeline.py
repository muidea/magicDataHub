"""Unit tests for online release pipeline helpers, lock consistency, and workflow definitions."""
import gzip
import hashlib
import http.client
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import tomllib
import unittest
from unittest import mock
import urllib.request
import zipfile

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS_DIR = ROOT / 'scripts'
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))


def load_module(name: str, rel_path: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / rel_path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


PREPARE = load_module('prepare_extensions', 'scripts/prepare-extensions.py')
STAGE = load_module('stage_vendor_drivers', 'scripts/stage-vendor-drivers.py')
UPDATE_LOCK = load_module('update_extension_lock', 'scripts/update-extension-lock.py')
BUILD_IMAGES = load_module('build_images', 'scripts/build-images.py')
RELEASE_IMAGES = load_module('release_images', 'scripts/release-images.py')


class ExtensionReleaseTests(unittest.TestCase):
    def test_validate_release_url_blocks_official_duckdb_and_non_https(self):
        for bad in (
            '',
            'http://github.com/muidea/duckdb-postgres/releases/download/v2.0.0/ext.gz',
            'https://extensions.duckdb.org/v2.0.0/linux_amd64/postgres_scanner.duckdb_extension.gz',
            'https://community-extensions.duckdb.org/v2.0.0/linux_amd64/ext.gz',
            'https://sub.duckdb.org/foo.gz',
            'https:///missing-host.gz',
        ):
            with self.subTest(url=bad):
                with self.assertRaises(SystemExit):
                    PREPARE.validate_release_url(bad)

        ok = 'https://github.com/muidea/duckdb-postgres/releases/download/v2.0.0-abc/postgres_scanner-v2.0.0-linux_amd64.duckdb_extension.gz'
        self.assertEqual(PREPARE.validate_release_url(ok), ok)
        self.assertEqual(
            PREPARE._parse_github_release_asset_url(ok),
            (
                'muidea',
                'duckdb-postgres',
                'v2.0.0-abc',
                'postgres_scanner-v2.0.0-linux_amd64.duckdb_extension.gz',
            ),
        )
        self.assertIsNone(PREPARE._parse_github_release_asset_url('https://example.com/releases/download/v1/a.gz'))
        self.assertIsNone(PREPARE._parse_github_release_asset_url('https://github.com/muidea/repo/archive/refs/tags/v1.tar.gz'))

    def test_decompress_and_verify_guards_limits_and_checksums(self):
        payload = b'custom-duckdb-extension-binary'
        expected = hashlib.sha256(payload).hexdigest()
        gz_payload = gzip.compress(payload)

        self.assertEqual(PREPARE.decompress_and_verify(payload, False, expected), payload)
        self.assertEqual(PREPARE.decompress_and_verify(gz_payload, True, expected), payload)

        with self.assertRaises(SystemExit):
            PREPARE.decompress_and_verify(payload, False, '0' * 64)

        big_payload = b'A' * 4096
        big_gz = gzip.compress(big_payload)
        with self.assertRaises(SystemExit):
            PREPARE.decompress_and_verify(
                big_gz,
                True,
                hashlib.sha256(big_payload).hexdigest(),
                max_decompressed=1024,
            )

        with self.assertRaises(SystemExit):
            PREPARE.decompress_and_verify(
                payload,
                False,
                expected,
                max_download=4,
            )

    def test_prepare_extensions_only_subset_and_gzip_local_source(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / 'src'
            dst = root / 'dst'
            src.mkdir()
            orig = dict(PREPARE.LOCK['extensions']['postgres'])
            fake_bin = b'fake-pg-scanner'
            fake_sha = hashlib.sha256(fake_bin).hexdigest()
            try:
                PREPARE.LOCK['extensions']['postgres']['sha256'] = fake_sha
                (src / 'postgres_scanner.duckdb_extension.gz').write_bytes(gzip.compress(fake_bin))
                PREPARE.prepare_extensions(dest=dst, source_dir=src, only_keys=['postgres'])
                manifest = json.loads((dst / 'manifest.json').read_text(encoding='utf-8'))
                self.assertEqual(list(manifest['extensions'].keys()), ['postgres'])
                out_file = dst / PREPARE.LOCK['extensions']['postgres']['path']
                self.assertEqual(out_file.read_bytes(), fake_bin)
            finally:
                PREPARE.LOCK['extensions']['postgres'] = orig

    def test_same_host_auth_redirect_handler_strips_auth_cross_host_and_blocks_banned(self):
        handler = PREPARE._SameHostAuthRedirectHandler()
        base_headers = {
            'User-Agent': 'magicDataHub-prepare-extensions',
            'Accept': 'application/octet-stream',
            'Authorization': 'Bearer secret-token',
        }
        empty_headers = http.client.HTTPMessage()

        cross_req = urllib.request.Request(
            'https://github.com/muidea/repo/releases/download/v2.0.0/a.gz',
            headers=base_headers,
        )
        redirected_cross = handler.redirect_request(
            cross_req,
            io.BytesIO(),
            302,
            'Found',
            empty_headers,
            'https://release-assets.githubusercontent.com/a.gz',
        )
        self.assertIsNotNone(redirected_cross)
        self.assertNotIn('authorization', {k.lower() for k, _ in redirected_cross.header_items()})
        self.assertEqual(redirected_cross.get_header('User-agent'), 'magicDataHub-prepare-extensions')
        self.assertEqual(redirected_cross.get_header('Accept'), 'application/octet-stream')

        same_req = urllib.request.Request('https://github.com/a', headers=base_headers)
        redirected_same = handler.redirect_request(
            same_req,
            io.BytesIO(),
            302,
            'Found',
            empty_headers,
            'https://github.com/b',
        )
        self.assertIsNotNone(redirected_same)
        self.assertEqual(redirected_same.get_header('Authorization'), 'Bearer secret-token')

        for bad_target in (
            'https://extensions.duckdb.org/v2.0.0/linux_amd64/postgres_scanner.duckdb_extension.gz',
            'http://example.com/ext.gz',
        ):
            with self.subTest(bad_target=bad_target):
                with self.assertRaises(SystemExit):
                    handler.redirect_request(cross_req, io.BytesIO(), 302, 'Found', empty_headers, bad_target)

    def test_parse_duckdb_extension_footer_extracts_version_and_rejects_invalid(self):
        def build_footer(abi=b'CPP', ext_ver=b'v2.0.0-919558cd4a', duck_ver=b'v2.0.0', plat=b'linux_amd64', fmt=b'4'):
            slots = [b'', b'', b'', abi, ext_ver, duck_ver, plat, fmt]
            trailer = b''.join(s.ljust(32, b'\x00') for s in slots) + b'\x00' * 256
            return b'ELF-header' + trailer

        parsed = UPDATE_LOCK.parse_duckdb_extension_footer(build_footer())
        self.assertEqual(parsed['extension_version'], 'v2.0.0-919558cd4a')
        self.assertEqual(parsed['duckdb_version'], 'v2.0.0')
        self.assertEqual(parsed['platform'], 'linux_amd64')
        self.assertEqual(parsed['format_version'], '4')

        for bad_payload in (
            b'too-short',
            build_footer(ext_ver=b''),
            build_footer(duck_ver=b'v1.5.0'),
            build_footer(plat=b'osx_arm64'),
            build_footer(fmt=b'3'),
        ):
            with self.subTest(size=len(bad_payload)):
                with self.assertRaises(SystemExit):
                    UPDATE_LOCK.parse_duckdb_extension_footer(bad_payload)

        self.assertEqual(
            UPDATE_LOCK.verify_extension_version(parsed, 'v2.0.0-919558cd4a'),
            'v2.0.0-919558cd4a',
        )
        mismatched = UPDATE_LOCK.parse_duckdb_extension_footer(build_footer(ext_ver=b'96e8eb295e'))
        with self.assertRaises(SystemExit):
            UPDATE_LOCK.verify_extension_version(mismatched, 'v2.0.0-96e8eb295e')


class VendorDriverStagingTests(unittest.TestCase):
    def _build_tar(self, tar_path: Path, entries: list[tuple[str, str, bytes | str, int]]) -> None:
        with tarfile.open(tar_path, 'w:gz') as tf:
            for name, kind, data, mode in entries:
                info = tarfile.TarInfo(name=name)
                info.mode = mode
                if kind == 'dir':
                    info.type = tarfile.DIRTYPE
                    tf.addfile(info)
                elif kind == 'sym':
                    info.type = tarfile.SYMTYPE
                    info.linkname = data
                    tf.addfile(info)
                else:
                    raw = data if isinstance(data, bytes) else data.encode('utf-8')
                    info.type = tarfile.REGTYPE
                    info.size = len(raw)
                    tf.addfile(info, io.BytesIO(raw))

    def test_safe_tar_extract_normalizes_modes_and_rejects_traversal(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            good_tar = tmp_dir / 'good.tar.gz'
            self._build_tar(good_tar, [
                ('opt/ibm/db2/clidriver/lib/libdb2.so', 'reg', b'elf', 0o555),
                ('opt/ibm/db2/clidriver/cfg/db2cli.ini', 'reg', b'cfg', 0o444),
                ('opt/ibm/db2/clidriver/lib/libdb2.so.1', 'sym', 'libdb2.so', 0o777),
            ])
            dest = tmp_dir / 'out'
            STAGE.safe_tar_extract(good_tar, 'opt/ibm/db2/clidriver', dest)
            self.assertEqual((dest / 'lib/libdb2.so').stat().st_mode & 0o777, 0o755)
            self.assertEqual((dest / 'cfg/db2cli.ini').stat().st_mode & 0o777, 0o644)
            self.assertTrue((dest / 'lib/libdb2.so.1').is_symlink())

            for bad_name, kind, payload in (
                ('opt/dameng/../../evil', 'reg', b'x'),
                ('opt/dameng/abs_link', 'sym', '/etc/passwd'),
                ('opt/dameng/sub/escape_link', 'sym', '../../outside'),
            ):
                bad_tar = tmp_dir / 'bad.tar.gz'
                self._build_tar(bad_tar, [(bad_name, kind, payload, 0o644)])
                with self.subTest(bad_name=bad_name):
                    with self.assertRaises(ValueError):
                        STAGE.safe_tar_extract(bad_tar, 'opt/dameng', tmp_dir / 'bad_out')

    def test_deduplicate_dameng_and_url_validation(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            (d / 'libcrypto.so.3').write_bytes(b'same-crypto')
            (d / 'libcrypto.so').write_bytes(b'same-crypto')
            (d / 'libssl.so.3').write_bytes(b'same-ssl')
            (d / 'libssl.so').write_bytes(b'different-ssl')
            STAGE.deduplicate_dameng(d)
            self.assertTrue((d / 'libcrypto.so').is_symlink())
            self.assertEqual((d / 'libcrypto.so').readlink().as_posix(), 'libcrypto.so.3')
            self.assertFalse((d / 'libssl.so').is_symlink())

        with self.assertRaises(ValueError):
            STAGE.validate_vendor_url('http://example.com/driver.zip')
        self.assertEqual(
            STAGE.validate_vendor_url('https://example.com/driver.zip'),
            'https://example.com/driver.zip',
        )


class RuntimeLockAndWorkflowTests(unittest.TestCase):
    def test_runtime_lock_and_dockerfiles_match(self):
        runtime = json.loads((ROOT / 'docker/runtime.lock.json').read_text(encoding='utf-8'))
        self.assertIn('@sha256:', runtime['core_base_image'])
        self.assertIn('@sha256:', runtime['base_image'])
        self.assertIn('@sha256:', runtime['odbc_base_image'])

        core_df = (ROOT / 'docker/runtime-core.Dockerfile').read_text(encoding='utf-8')
        self.assertIn(f"ARG CORE_BASE_IMAGE={runtime['core_base_image']}\n", core_df)

        for df_rel in ('docker/Dockerfile', 'docker/plugin.Dockerfile', 'docker/plugin-odbc-base.Dockerfile'):
            text = (ROOT / df_rel).read_text(encoding='utf-8')
            self.assertIn(f"ARG BASE_IMAGE={runtime['base_image']}\n", text, df_rel)

        child_df = (ROOT / 'docker/plugin-child.Dockerfile').read_text(encoding='utf-8')
        self.assertIn('ARG BASE_IMAGE=mdh-odbc-plugin-base:local\n', child_df)

    def test_sources_json_has_all_pinned_extension_metadata(self):
        sources = json.loads((ROOT / 'scripts/acceptance/sources.json').read_text(encoding='utf-8'))
        expected_keys = {'postgres', 'mysql', 'oracle', 'sqlserver', 'odbc_catalog', 'pg_adapter'}
        self.assertEqual(set(sources['extensions'].keys()), expected_keys)
        for key, entry in sources['extensions'].items():
            self.assertTrue(entry['repo'].startswith('muidea/'), key)
            self.assertEqual(entry['branch'], '2.0.0', key)
            self.assertRegex(entry['sha256'], r'^[0-9a-f]{64}$', key)
            self.assertTrue(entry['release_url'].startswith(f"https://github.com/{entry['repo']}/"), key)
            self.assertIn(f"/releases/download/{entry['version']}/", entry['release_url'], key)
            PREPARE.validate_release_url(entry['release_url'])

    @staticmethod
    def _normalize_yaml_on_key(doc: object) -> object:
        if isinstance(doc, dict) and 'on' not in doc:
            for alias in (True, 'true'):
                if alias in doc and isinstance(doc[alias], dict):
                    normalized = dict(doc)
                    normalized['on'] = normalized[alias]
                    return normalized
        return doc

    @staticmethod
    def _load_yaml(path: Path) -> dict | None:
        text = path.read_text(encoding='utf-8')
        try:
            import yaml  # type: ignore[import-not-found]
            return RuntimeLockAndWorkflowTests._normalize_yaml_on_key(yaml.safe_load(text))
        except ModuleNotFoundError:
            ruby = shutil.which('ruby')
            if ruby:
                proc = subprocess.run(
                    [ruby, '-ryaml', '-rjson', '-e', 'puts JSON.generate(YAML.safe_load(File.read(ARGV[0]), aliases: true))', str(path)],
                    check=True,
                    capture_output=True,
                    text=True,
                )
                return RuntimeLockAndWorkflowTests._normalize_yaml_on_key(json.loads(proc.stdout))
            return None

    def test_workflows_and_template_parse_without_direct_input_interpolation(self):
        yml_paths = [
            *sorted((ROOT / '.github/workflows').glob('*.yml')),
            ROOT / 'docker/templates/duckdb-extension-release.yml',
        ]
        for path in yml_paths:
            text = path.read_text(encoding='utf-8')
            self.assertFalse(
                any(line.startswith('\t') for line in text.splitlines()),
                f'{path} contains leading tab indentation',
            )
            doc = self._load_yaml(path)
            if doc is not None:
                self.assertIsInstance(doc, dict, str(path))
                for job_name, job in doc.get('jobs', {}).items():
                    for idx, step in enumerate(job.get('steps', [])):
                        run_script = step.get('run', '')
                        if run_script:
                            self.assertNotIn(
                                '${{ inputs.',
                                run_script,
                                f'{path} job={job_name} step={idx} interpolates inputs directly inside run:',
                            )
            else:
                run_indent = None
                for lineno, line in enumerate(text.splitlines(), 1):
                    stripped = line.lstrip(' ')
                    indent = len(line) - len(stripped)
                    if run_indent is not None:
                        if stripped and indent <= run_indent:
                            run_indent = None
                        else:
                            self.assertNotIn(
                                '${{ inputs.',
                                line,
                                f'{path}:{lineno} interpolates inputs directly inside run:',
                            )
                    if stripped.startswith('run:'):
                        after = stripped[4:].strip()
                        if after in ('|', '|-', '>', '>-'):
                            run_indent = indent
                        else:
                            self.assertNotIn(
                                '${{ inputs.',
                                after,
                                f'{path}:{lineno} interpolates inputs directly inside run:',
                            )

    def test_release_workflow_cache_keys_avoid_commas(self):
        rel_wf = ROOT / '.github/workflows/release-images.yml'
        text = rel_wf.read_text(encoding='utf-8')
        key_lines = [line.strip() for line in text.splitlines() if line.lstrip().startswith('key:')]
        self.assertTrue(any('needs.plan.outputs.ext_keys_slug' in line for line in key_lines), key_lines)
        for line in key_lines:
            self.assertNotIn('needs.plan.outputs.ext_keys }}', line)
            self.assertNotIn(',', line)

    def test_release_workflow_uses_docker_buildx_driver(self):
        rel_wf = ROOT / '.github/workflows/release-images.yml'
        lines = rel_wf.read_text(encoding='utf-8').splitlines()
        idx = next((i for i, l in enumerate(lines) if 'docker/setup-buildx-action@' in l), None)
        self.assertIsNotNone(idx, 'Missing docker/setup-buildx-action step in release-images.yml')
        block = '\n'.join(lines[idx:idx + 4])
        self.assertIn('driver: docker', block)

    def test_dockerfile_and_build_script_declare_platform_oci_baseline(self):
        dockerfile = (ROOT / 'docker/Dockerfile').read_text(encoding='utf-8')
        for expected in (
            'EXPOSE 5432/tcp 8080/tcp 1883/tcp 8083/tcp',
            'VOLUME ["/opt/magicdatahub/var"]',
            'USER 65532:65532',
            'STOPSIGNAL SIGTERM',
        ):
            self.assertIn(expected, dockerfile)

        build_script = (ROOT / 'scripts/build-images.py').read_text(encoding='utf-8')
        for label in (
            'io.platform.application=magicDataHub',
            'io.platform.role=service',
        ):
            self.assertIn(label, build_script)
        self.assertNotIn('io.platform.runtime-provider=dataIntegration', build_script)
        self.assertEqual(
            RELEASE_IMAGES.PLATFORM_IMAGE_LABELS,
            {
                'io.platform.application': 'magicDataHub',
                'io.platform.role': 'service',
            },
        )
        self.assertNotIn('io.platform.runtime-provider', RELEASE_IMAGES.PLATFORM_IMAGE_LABELS)

        runtime_core = (ROOT / 'docker/runtime-core.Dockerfile').read_text(encoding='utf-8')
        self.assertIn('USER 65532:65532', runtime_core)
        self.assertIn('chmod -R a+rX /opt/magicdatahub', runtime_core)

    def test_build_images_normalizes_layer_permissions_and_platform_tag(self):
        with tempfile.TemporaryDirectory() as tmp:
            layer = Path(tmp) / 'layer'
            (layer / 'bin').mkdir(parents=True)
            (layer / 'lib').mkdir(parents=True)
            (layer / 'config').mkdir(parents=True)
            service_bin = layer / 'bin/service'
            shared_lib = layer / 'lib/libduckdb.so'
            cfg_file = layer / 'config/host.toml'
            service_bin.write_bytes(b'elf')
            shared_lib.write_bytes(b'so')
            cfg_file.write_text('mode = "integrated"\n', encoding='utf-8')

            os.chmod(layer, 0o700)
            os.chmod(layer / 'bin', 0o700)
            os.chmod(service_bin, 0o700)
            os.chmod(shared_lib, 0o600)
            os.chmod(cfg_file, 0o600)

            BUILD_IMAGES.normalize_layer_permissions(layer, executable_rel_paths=('bin/service',))
            self.assertEqual(os.stat(layer).st_mode & 0o777, 0o755)
            self.assertEqual(os.stat(layer / 'bin').st_mode & 0o777, 0o755)
            self.assertEqual(os.stat(service_bin).st_mode & 0o777, 0o755)
            self.assertEqual(os.stat(shared_lib).st_mode & 0o777, 0o755)
            self.assertEqual(os.stat(cfg_file).st_mode & 0o777, 0o644)

        self.assertEqual(
            BUILD_IMAGES.validate_platform_tag('docker.io/muidea/magicdatahub:master'),
            'docker.io/muidea/magicdatahub:master',
        )
        self.assertEqual(
            BUILD_IMAGES.validate_platform_tag('muidea/magicdatahub:v0.2.0'),
            'muidea/magicdatahub:v0.2.0',
        )
        for bad_tag in ('', 'latest', 'muidea/magicdatahub:bad tag', 'muidea/magicdatahub:$TAG', 'BadCase/Repo:master'):
            with self.assertRaises(SystemExit):
                BUILD_IMAGES.validate_platform_tag(bad_tag)

    def test_release_images_validate_platform_repo_and_compute_plan(self):
        self.assertEqual(
            RELEASE_IMAGES.validate_platform_repo('docker.io/muidea/magicdatahub'),
            'docker.io/muidea/magicdatahub',
        )
        self.assertEqual(
            RELEASE_IMAGES.validate_platform_repo('muidea/magicdatahub'),
            'muidea/magicdatahub',
        )
        for bad_repo in (
            '',
            'magicdatahub',
            'Muidea/magicdatahub',
            'docker.io/muidea/magicdatahub:master',
            'docker.io/muidea/magic datahub',
            'docker.io/muidea/$REPO',
        ):
            with self.subTest(bad_repo=bad_repo):
                with self.assertRaises(SystemExit):
                    RELEASE_IMAGES.validate_platform_repo(bad_repo)

        core_plan = RELEASE_IMAGES.compute_image_plan(
            tag_prefix='ghcr.io/muidea',
            version='master',
            target='core-only',
            selected_plugins=[],
            also_latest=False,
            platform_repo='docker.io/muidea/magicdatahub',
        )
        self.assertEqual(
            core_plan['images'],
            [
                'ghcr.io/muidea/mqtt-server:master',
                'ghcr.io/muidea/fedengine-server:master',
                'ghcr.io/muidea/datahub-server:master',
            ],
        )
        self.assertEqual(core_plan['latest_images'], [])
        self.assertEqual(core_plan['platform_images'], ['docker.io/muidea/magicdatahub:master'])
        self.assertEqual(core_plan['platform_latest_images'], [])

        all_plan = RELEASE_IMAGES.compute_image_plan(
            tag_prefix='ghcr.io/muidea',
            version='v0.2.0',
            target='all',
            selected_plugins=['sqlserver', 'oracle'],
            also_latest=True,
            platform_repo='docker.io/muidea/magicdatahub',
        )
        self.assertEqual(
            all_plan['images'],
            [
                'ghcr.io/muidea/mqtt-server:v0.2.0',
                'ghcr.io/muidea/fedengine-server:v0.2.0',
                'ghcr.io/muidea/datahub-server:v0.2.0',
                'ghcr.io/muidea/datahub-plugin-sqlserver:v0.2.0',
                'ghcr.io/muidea/datahub-plugin-oracle:v0.2.0',
            ],
        )
        self.assertEqual(
            all_plan['latest_images'],
            [
                'ghcr.io/muidea/mqtt-server:latest',
                'ghcr.io/muidea/fedengine-server:latest',
                'ghcr.io/muidea/datahub-server:latest',
                'ghcr.io/muidea/datahub-plugin-sqlserver:latest',
                'ghcr.io/muidea/datahub-plugin-oracle:latest',
            ],
        )
        self.assertEqual(all_plan['platform_images'], ['docker.io/muidea/magicdatahub:v0.2.0'])
        self.assertEqual(all_plan['platform_latest_images'], ['docker.io/muidea/magicdatahub:latest'])

        plugin_plan = RELEASE_IMAGES.compute_image_plan(
            tag_prefix='ghcr.io/muidea',
            version='v0.2.0',
            target='plugins-only',
            selected_plugins=['sqlserver'],
            also_latest=True,
            platform_repo='docker.io/muidea/magicdatahub',
        )
        self.assertEqual(plugin_plan['images'], ['ghcr.io/muidea/datahub-plugin-sqlserver:v0.2.0'])
        self.assertEqual(plugin_plan['latest_images'], ['ghcr.io/muidea/datahub-plugin-sqlserver:latest'])
        self.assertEqual(plugin_plan['platform_images'], [])
        self.assertEqual(plugin_plan['platform_latest_images'], [])

    def test_normalize_yaml_on_key_handles_pyyaml_and_ruby_json_fallbacks(self):
        self.assertEqual(
            self._normalize_yaml_on_key({'on': {'push': {}}}),
            {'on': {'push': {}}},
        )
        pyyaml_doc = self._normalize_yaml_on_key({True: {'push': {'branches': ['master']}}})
        self.assertEqual(pyyaml_doc['on'], {'push': {'branches': ['master']}})

        ruby_json_doc = self._normalize_yaml_on_key({'true': {'push': {'branches': ['master']}}})
        self.assertEqual(ruby_json_doc['on'], {'push': {'branches': ['master']}})

        rel_wf = ROOT / '.github/workflows/release-images.yml'
        doc = self._load_yaml(rel_wf)
        self.assertIsInstance(doc, dict)
        simulated_ruby_doc = json.loads(json.dumps({(k if k not in ('on', True) else True): v for k, v in doc.items() if k is not True}))
        self.assertIn('true', simulated_ruby_doc)
        self.assertNotIn('on', simulated_ruby_doc)
        normalized = self._normalize_yaml_on_key(simulated_ruby_doc)
        self.assertIsInstance(normalized['on'], dict)
        self.assertIn('push', normalized['on'])
        self.assertIn('workflow_dispatch', normalized['on'])

    def test_release_workflow_declares_dockerhub_publish_and_secrets(self):
        rel_wf = ROOT / '.github/workflows/release-images.yml'
        doc = self._load_yaml(rel_wf)
        self.assertIsInstance(doc, dict)

        on_cfg = doc.get('on') or doc.get(True) or doc.get('true')
        self.assertIsInstance(on_cfg, dict)
        self.assertIn('master', on_cfg['push']['branches'])
        self.assertIn('v*', on_cfg['push']['tags'])
        registry_input = on_cfg['workflow_dispatch']['inputs']['registry']
        self.assertEqual(registry_input['default'], 'both')
        self.assertEqual(registry_input['options'], ['both', 'dockerhub', 'ghcr'])

        plan_outputs = doc['jobs']['plan']['outputs']
        self.assertIn('push_ghcr', plan_outputs)
        self.assertIn('push_dockerhub', plan_outputs)

        pkg_steps = doc['jobs']['package-and-verify']['steps']
        ghcr_login = next(s for s in pkg_steps if s.get('name') == 'Log in to GitHub Container Registry')
        self.assertEqual(ghcr_login.get('if'), "needs.plan.outputs.push_ghcr == 'true'")

        dh_validate = next(s for s in pkg_steps if s.get('name') == 'Validate Docker Hub credentials')
        self.assertEqual(dh_validate.get('if'), "needs.plan.outputs.push_dockerhub == 'true'")
        self.assertEqual(dh_validate['env']['DOCKER_USERNAME'], '${{ secrets.DOCKER_USERNAME }}')
        self.assertEqual(dh_validate['env']['DOCKER_PASSWORD'], '${{ secrets.DOCKER_PASSWORD }}')

        dh_login = next(s for s in pkg_steps if s.get('name') == 'Log in to Docker Hub')
        self.assertEqual(dh_login.get('if'), "needs.plan.outputs.push_dockerhub == 'true'")
        self.assertTrue(dh_login['uses'].startswith('docker/login-action@'))
        self.assertEqual(dh_login['with']['username'], '${{ secrets.DOCKER_USERNAME }}')
        self.assertEqual(dh_login['with']['password'], '${{ secrets.DOCKER_PASSWORD }}')

        build_step = next(s for s in pkg_steps if s.get('name') == 'Build, verify, and optionally publish OCI images')
        self.assertEqual(build_step['env']['DOCKER_USERNAME'], '${{ secrets.DOCKER_USERNAME }}')
        self.assertIn('--platform-repo', build_step['run'])
        self.assertIn('--push-platform', build_step['run'])

    def test_release_workflow_plan_script_scenarios(self):
        rel_wf = ROOT / '.github/workflows/release-images.yml'
        doc = self._load_yaml(rel_wf)
        self.assertIsInstance(doc, dict)
        resolve_step = next(s for s in doc['jobs']['plan']['steps'] if s.get('id') == 'resolve')
        run_block = resolve_step['run']
        marker = "python3 - <<'PY'\n"
        self.assertIn(marker, run_block)
        raw_script = run_block.split(marker, 1)[1]
        if raw_script.endswith('\nPY\n'):
            raw_script = raw_script[:-4]
        elif raw_script.endswith('\nPY'):
            raw_script = raw_script[:-3]
        py_script = textwrap.dedent(raw_script)

        def run_plan(extra_env: dict[str, str], expect_fail: bool = False) -> dict[str, str] | None:
            with tempfile.TemporaryDirectory() as tmp:
                out_file = Path(tmp) / 'github_output.txt'
                env = os.environ.copy()
                env.update({
                    'GITHUB_OUTPUT': str(out_file),
                    'COMMIT_SHA': 'abcdef1234567890',
                    'INPUT_VERSION': '',
                    'INPUT_TARGET': 'all',
                    'INPUT_PLUGINS': 'sqlserver,oracle,db2,hana,dameng',
                    'INPUT_PROFILE': 'release',
                    'INPUT_ALSO_LATEST': 'false',
                    'INPUT_PUSH': 'false',
                    'INPUT_REGISTRY': 'both',
                    'INPUT_EXT_BASE_URL': '',
                    'INPUT_PUBLISH_GITHUB_RELEASE': 'false',
                })
                env.update(extra_env)
                proc = subprocess.run(
                    [sys.executable, '-B', '-c', py_script],
                    cwd=ROOT,
                    env=env,
                    capture_output=True,
                    text=True,
                )
                if expect_fail:
                    self.assertNotEqual(proc.returncode, 0, proc.stdout)
                    return None
                self.assertEqual(proc.returncode, 0, proc.stderr)
                parsed: dict[str, str] = {}
                for line in out_file.read_text(encoding='utf-8').splitlines():
                    key, val = line.split('=', 1)
                    parsed[key] = val
                return parsed

        workspace_version = tomllib.loads((ROOT / 'Cargo.toml').read_text(encoding='utf-8'))['workspace']['package']['version']

        master_out = run_plan({
            'EVENT_NAME': 'push',
            'REF_TYPE': 'branch',
            'REF_NAME': 'master',
        })
        self.assertEqual(master_out['version'], 'master')
        self.assertEqual(master_out['target'], 'core-only')
        self.assertEqual(master_out['plugins'], '')
        self.assertEqual(master_out['also_latest'], 'false')
        self.assertEqual(master_out['push'], 'true')
        self.assertEqual(master_out['push_ghcr'], 'true')
        self.assertEqual(master_out['push_dockerhub'], 'true')
        self.assertEqual(master_out['bundle_version'], workspace_version)
        self.assertEqual(master_out['release_tag'], '')
        self.assertEqual(master_out['has_release_version'], 'false')
        self.assertEqual(master_out['is_prerelease'], 'false')
        self.assertEqual(master_out['package_bundle'], 'true')
        self.assertEqual(master_out['publish_github_release'], 'false')
        self.assertEqual(master_out['skip_build'], 'false')
        self.assertIn('pg_adapter', master_out['ext_keys'].split(','))

        master_docs_only = run_plan({
            'EVENT_NAME': 'push',
            'REF_TYPE': 'branch',
            'REF_NAME': 'master',
            'CHANGED_FILES': 'docs/release-checklist.md\nREADME.md',
        })
        self.assertEqual(master_docs_only['skip_build'], 'true')
        self.assertEqual(master_docs_only['push'], 'false')
        self.assertEqual(master_docs_only['push_ghcr'], 'false')
        self.assertEqual(master_docs_only['push_dockerhub'], 'false')
        self.assertEqual(master_docs_only['package_bundle'], 'false')

        master_mixed = run_plan({
            'EVENT_NAME': 'push',
            'REF_TYPE': 'branch',
            'REF_NAME': 'master',
            'CHANGED_FILES': 'docs/release-checklist.md\nscripts/release-images.py',
        })
        self.assertEqual(master_mixed['skip_build'], 'false')
        self.assertEqual(master_mixed['push'], 'true')
        self.assertEqual(master_mixed['package_bundle'], 'true')

        tag_docs_only = run_plan({
            'EVENT_NAME': 'push',
            'REF_TYPE': 'tag',
            'REF_NAME': 'v0.3.2',
            'CHANGED_FILES': 'docs/release-checklist.md',
        })
        self.assertEqual(tag_docs_only['skip_build'], 'false')
        self.assertEqual(tag_docs_only['push'], 'true')
        self.assertEqual(tag_docs_only['publish_github_release'], 'true')

        tag_out = run_plan({
            'EVENT_NAME': 'push',
            'REF_TYPE': 'tag',
            'REF_NAME': 'v0.2.0',
        })
        self.assertEqual(tag_out['version'], 'v0.2.0')
        self.assertEqual(tag_out['target'], 'all')
        self.assertEqual(tag_out['also_latest'], 'true')
        self.assertEqual(tag_out['push'], 'true')
        self.assertEqual(tag_out['push_ghcr'], 'true')
        self.assertEqual(tag_out['push_dockerhub'], 'true')
        self.assertEqual(tag_out['bundle_version'], '0.2.0')
        self.assertEqual(tag_out['release_tag'], 'v0.2.0')
        self.assertEqual(tag_out['has_release_version'], 'true')
        self.assertEqual(tag_out['is_prerelease'], 'false')
        self.assertEqual(tag_out['package_bundle'], 'true')
        self.assertEqual(tag_out['publish_github_release'], 'true')
        self.assertIn('pg_adapter', tag_out['ext_keys'].split(','))

        rc_out = run_plan({
            'EVENT_NAME': 'push',
            'REF_TYPE': 'tag',
            'REF_NAME': 'v0.2.0-rc.1',
        })
        self.assertEqual(rc_out['also_latest'], 'false')
        self.assertEqual(rc_out['push_ghcr'], 'true')
        self.assertEqual(rc_out['push_dockerhub'], 'true')
        self.assertEqual(rc_out['bundle_version'], '0.2.0')
        self.assertEqual(rc_out['release_tag'], 'v0.2.0-rc.1')
        self.assertEqual(rc_out['has_release_version'], 'true')
        self.assertEqual(rc_out['is_prerelease'], 'true')
        self.assertEqual(rc_out['package_bundle'], 'true')
        self.assertEqual(rc_out['publish_github_release'], 'true')

        dry_out = run_plan({
            'EVENT_NAME': 'workflow_dispatch',
            'REF_TYPE': 'branch',
            'REF_NAME': 'master',
            'INPUT_PUSH': 'false',
        })
        self.assertEqual(dry_out['version'], 'dev-abcdef12')
        self.assertEqual(dry_out['push'], 'false')
        self.assertEqual(dry_out['push_ghcr'], 'false')
        self.assertEqual(dry_out['push_dockerhub'], 'false')
        self.assertEqual(dry_out['bundle_version'], workspace_version)
        self.assertEqual(dry_out['has_release_version'], 'false')
        self.assertEqual(dry_out['package_bundle'], 'true')
        self.assertEqual(dry_out['publish_github_release'], 'false')

        manual_rel_out = run_plan({
            'EVENT_NAME': 'workflow_dispatch',
            'REF_TYPE': 'branch',
            'REF_NAME': 'master',
            'INPUT_VERSION': '0.2.1',
            'INPUT_TARGET': 'core-only',
            'INPUT_PUSH': 'true',
            'INPUT_PUBLISH_GITHUB_RELEASE': 'true',
        })
        self.assertEqual(manual_rel_out['version'], 'v0.2.1')
        self.assertEqual(manual_rel_out['bundle_version'], '0.2.1')
        self.assertEqual(manual_rel_out['release_tag'], 'v0.2.1')
        self.assertEqual(manual_rel_out['has_release_version'], 'true')
        self.assertEqual(manual_rel_out['is_prerelease'], 'false')
        self.assertEqual(manual_rel_out['package_bundle'], 'true')
        self.assertEqual(manual_rel_out['publish_github_release'], 'true')

        dh_core = run_plan({
            'EVENT_NAME': 'workflow_dispatch',
            'REF_TYPE': 'branch',
            'REF_NAME': 'master',
            'INPUT_VERSION': 'master',
            'INPUT_TARGET': 'core-only',
            'INPUT_PUSH': 'true',
            'INPUT_REGISTRY': 'dockerhub',
        })
        self.assertEqual(dh_core['target'], 'core-only')
        self.assertEqual(dh_core['push'], 'true')
        self.assertEqual(dh_core['push_ghcr'], 'false')
        self.assertEqual(dh_core['push_dockerhub'], 'true')
        self.assertEqual(dh_core['package_bundle'], 'true')

        ghcr_only = run_plan({
            'EVENT_NAME': 'workflow_dispatch',
            'REF_TYPE': 'branch',
            'REF_NAME': 'master',
            'INPUT_PUSH': 'true',
            'INPUT_REGISTRY': 'ghcr',
        })
        self.assertEqual(ghcr_only['push'], 'true')
        self.assertEqual(ghcr_only['push_ghcr'], 'true')
        self.assertEqual(ghcr_only['push_dockerhub'], 'false')
        self.assertEqual(ghcr_only['package_bundle'], 'true')

        both_plugins = run_plan({
            'EVENT_NAME': 'workflow_dispatch',
            'REF_TYPE': 'branch',
            'REF_NAME': 'master',
            'INPUT_TARGET': 'plugins-only',
            'INPUT_PLUGINS': 'sqlserver',
            'INPUT_PUSH': 'true',
            'INPUT_REGISTRY': 'both',
        })
        self.assertEqual(both_plugins['push'], 'true')
        self.assertEqual(both_plugins['push_ghcr'], 'true')
        self.assertEqual(both_plugins['push_dockerhub'], 'false')
        self.assertEqual(both_plugins['package_bundle'], 'false')
        self.assertEqual(both_plugins['publish_github_release'], 'false')

        run_plan(
            {
                'EVENT_NAME': 'workflow_dispatch',
                'REF_TYPE': 'branch',
                'REF_NAME': 'master',
                'INPUT_TARGET': 'plugins-only',
                'INPUT_PLUGINS': 'sqlserver',
                'INPUT_PUSH': 'true',
                'INPUT_REGISTRY': 'dockerhub',
            },
            expect_fail=True,
        )

        run_plan(
            {
                'EVENT_NAME': 'workflow_dispatch',
                'REF_TYPE': 'branch',
                'REF_NAME': 'master',
                'INPUT_TARGET': 'plugins-only',
                'INPUT_PLUGINS': 'sqlserver',
                'INPUT_PUBLISH_GITHUB_RELEASE': 'true',
            },
            expect_fail=True,
        )

    def test_pg_adapter_builtin_extension_and_lock_naming(self):
        self.assertEqual(UPDATE_LOCK.logical_scanner_filename('pg_adapter'), 'pg_adapter.duckdb_extension')
        self.assertEqual(
            UPDATE_LOCK.logical_scanner_filename('postgres'),
            'postgres_scanner.duckdb_extension',
        )
        self.assertIn('pg_adapter', BUILD_IMAGES.BUILTIN_EXTENSION_KEYS)
        release_images = load_module('release_images_pg_adapter', 'scripts/release-images.py')
        self.assertIn('pg_adapter', release_images.needed_extensions('core-only', []))
        self.assertIn('pg_adapter', release_images.needed_extensions('all', ['oracle']))
        sources = json.loads((ROOT / 'scripts/acceptance/sources.json').read_text(encoding='utf-8'))
        self.assertEqual(
            sources['extensions']['pg_adapter']['path'],
            'v2.0.0/linux_amd64/pg_adapter.duckdb_extension',
        )

    def test_parse_push_digest_and_extract_repo_digest(self):
        dh_digest = 'sha256:' + 'a' * 64
        ghcr_digest = 'sha256:' + 'b' * 64
        push_out = '\n'.join([
            'The push refers to repository [docker.io/muidea/magicdatahub]',
            'abcdef123456: Pushed',
            f'v0.2.1: digest: {dh_digest} size: 2210',
        ])
        self.assertEqual(RELEASE_IMAGES.parse_push_digest(push_out), dh_digest)
        self.assertIsNone(RELEASE_IMAGES.parse_push_digest('no digest line here'))

        self.assertEqual(
            RELEASE_IMAGES.extract_repo_digest(
                'docker.io/muidea/magicdatahub:v0.2.1',
                [f'muidea/magicdatahub@{dh_digest}'],
            ),
            dh_digest,
        )
        self.assertEqual(
            RELEASE_IMAGES.extract_repo_digest(
                'docker.io/muidea/magicdatahub:v0.2.1',
                [f'docker.io/muidea/magicdatahub@{dh_digest}'],
            ),
            dh_digest,
        )
        self.assertEqual(
            RELEASE_IMAGES.extract_repo_digest(
                'ghcr.io/muidea/datahub-server:v0.2.1',
                [f'ghcr.io/muidea/datahub-server@{ghcr_digest}'],
            ),
            ghcr_digest,
        )
        self.assertIsNone(
            RELEASE_IMAGES.extract_repo_digest(
                'docker.io/muidea/magicdatahub:v0.2.1',
                [f'other/repo@{dh_digest}', 'muidea/magicdatahub@sha256:nothex'],
            )
        )

    def test_resolve_bundle_image_and_cli(self):
        dh_digest = 'sha256:' + '1' * 64
        ghcr_digest = 'sha256:' + '2' * 64
        dh_manifest = {
            'tag_prefix': 'ghcr.io/muidea',
            'platform_repo': 'docker.io/muidea/magicdatahub',
            'version': 'v0.2.1',
            'target': 'all',
            'pushed': True,
            'pushed_platform': True,
            'images': [
                {'image': 'ghcr.io/muidea/datahub-server:v0.2.1', 'repo_digest': ghcr_digest},
            ],
            'platform_images': [
                {'image': 'docker.io/muidea/magicdatahub:v0.2.1', 'repo_digest': dh_digest},
            ],
        }
        self.assertEqual(
            RELEASE_IMAGES.resolve_bundle_image(dh_manifest),
            {
                'image_ref': 'docker.io/muidea/magicdatahub',
                'image_tag': 'v0.2.1',
                'image_digest': dh_digest,
                'digest_source': 'dockerhub',
                'images_pushed': True,
            },
        )

        ghcr_manifest = dict(dh_manifest, pushed_platform=False, platform_images=[])
        self.assertEqual(
            RELEASE_IMAGES.resolve_bundle_image(ghcr_manifest),
            {
                'image_ref': 'ghcr.io/muidea/datahub-server',
                'image_tag': 'v0.2.1',
                'image_digest': ghcr_digest,
                'digest_source': 'ghcr',
                'images_pushed': True,
            },
        )

        dry_manifest = dict(dh_manifest, pushed=False, pushed_platform=False, platform_repo=None)
        self.assertEqual(
            RELEASE_IMAGES.resolve_bundle_image(dry_manifest, dockerhub_namespace='MyOrg'),
            {
                'image_ref': 'docker.io/myorg/magicdatahub',
                'image_tag': 'v0.2.1',
                'image_digest': RELEASE_IMAGES.PLACEHOLDER_DIGEST,
                'digest_source': 'placeholder',
                'images_pushed': False,
            },
        )

        missing_digest = dict(
            dh_manifest,
            platform_images=[{'image': 'docker.io/muidea/magicdatahub:v0.2.1', 'repo_digest': None}],
        )
        with self.assertRaises(SystemExit):
            RELEASE_IMAGES.resolve_bundle_image(missing_digest)

        with self.assertRaises(SystemExit):
            RELEASE_IMAGES.resolve_bundle_image(dict(dh_manifest, target='plugins-only'))

        with tempfile.TemporaryDirectory() as tmp:
            mf = Path(tmp) / 'release-manifest.json'
            mf.write_text(json.dumps(dh_manifest), encoding='utf-8')
            proc = subprocess.run(
                [sys.executable, '-B', str(ROOT / 'scripts/release-images.py'), '--resolve-bundle-image', str(mf)],
                cwd=ROOT,
                check=True,
                capture_output=True,
                text=True,
            )
            self.assertEqual(json.loads(proc.stdout)['image_digest'], dh_digest)

    def test_workflows_wire_magicplatform_bundle_packaging(self):
        rel_doc = self._load_yaml(ROOT / '.github/workflows/release-images.yml')
        self.assertIsInstance(rel_doc, dict)
        on_cfg = rel_doc.get('on') or rel_doc.get(True) or rel_doc.get('true')
        pub_input = on_cfg['workflow_dispatch']['inputs']['publish_github_release']
        self.assertEqual(pub_input['type'], 'boolean')
        self.assertEqual(pub_input['default'], False)

        plan_outputs = rel_doc['jobs']['plan']['outputs']
        for key in (
            'bundle_version',
            'release_tag',
            'has_release_version',
            'is_prerelease',
            'package_bundle',
            'publish_github_release',
        ):
            self.assertIn(key, plan_outputs)

        bundle_job = rel_doc['jobs']['package-magicplatform-bundle']
        self.assertEqual(bundle_job['needs'], ['plan', 'package-and-verify'])
        self.assertEqual(bundle_job['if'], "needs.plan.outputs.package_bundle == 'true'")
        self.assertEqual(bundle_job['permissions'], {'contents': 'write'})
        step_uses = [s['uses'] for s in bundle_job['steps'] if 'uses' in s]
        for ref in step_uses:
            self.assertRegex(ref, r'@[0-9a-f]{40}$', ref)
        self.assertTrue(any('actions/upload-artifact@' in ref for ref in step_uses))
        rel_step = next(s for s in bundle_job['steps'] if s.get('name') == 'Create or update GitHub Release')
        self.assertEqual(rel_step['if'], "steps.bundle.outputs.should_create_release == 'true'")
        self.assertIn('gh release', rel_step['run'])

        verify_doc = self._load_yaml(ROOT / '.github/workflows/verify.yml')
        self.assertIsInstance(verify_doc, dict)
        verify_steps = verify_doc['jobs']['source']['steps']
        bundle_step = next(s for s in verify_steps if s.get('name') == 'Verify magicPlatform native application bundle')
        self.assertIn('scripts/package-release.sh', bundle_step['run'])
        self.assertIn('sha256sum -c SHA256SUMS.txt', bundle_step['run'])

    def test_package_release_end_to_end_and_verify_tamper_rejection(self):
        test_digest = 'sha256:' + 'c' * 64
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / 'out'
            env = os.environ.copy()
            env.update({
                'VERSION': '0.2.9',
                'IMAGE_REF': 'docker.io/muidea/magicdatahub',
                'IMAGE_TAG': 'v0.2.9',
                'IMAGE_DIGEST': test_digest,
                'OUT_DIR': str(out_dir),
            })
            subprocess.run(
                ['bash', str(ROOT / 'scripts/package-release.sh')],
                cwd=ROOT,
                env=env,
                check=True,
                capture_output=True,
                text=True,
            )
            zip_path = out_dir / 'magicDataHub-0.2.9-magicplatform-bundle.zip'
            zip_sha = out_dir / 'magicDataHub-0.2.9-magicplatform-bundle.zip.sha256'
            cat_path = out_dir / 'authorization-catalog-0.2.9.json'
            sums_path = out_dir / 'SHA256SUMS.txt'
            for path in (zip_path, zip_sha, cat_path, sums_path):
                self.assertTrue(path.is_file(), f'missing {path}')
            subprocess.run(['sha256sum', '-c', 'SHA256SUMS.txt'], cwd=out_dir, check=True, capture_output=True)

            with zipfile.ZipFile(zip_path, 'r') as zf:
                self.assertEqual(len(zf.namelist()), 9)
                img_doc = json.loads(zf.read('release/image.json').decode('utf-8'))
                rel_doc = json.loads(zf.read('release/release.json').decode('utf-8'))
                nr_doc = json.loads(zf.read('deployment/native-runtime.json').decode('utf-8'))
                zip_cat = zf.read('release/authorization-catalog.json')

            self.assertEqual(img_doc['reference'], 'docker.io/muidea/magicdatahub')
            self.assertEqual(img_doc['tag'], 'v0.2.9')
            self.assertEqual(img_doc['digest'], test_digest)
            self.assertEqual(rel_doc['version'], '0.2.9')
            self.assertEqual(rel_doc['imageDigest'], test_digest)
            self.assertEqual(nr_doc['components'][0]['image']['digest'], test_digest)
            self.assertEqual(cat_path.read_bytes(), zip_cat)

            tampered = out_dir / 'tampered.zip'
            with zipfile.ZipFile(zip_path, 'r') as src_zf, zipfile.ZipFile(tampered, 'w', compression=zipfile.ZIP_DEFLATED) as dst_zf:
                for info in src_zf.infolist():
                    data = src_zf.read(info.filename)
                    if info.filename == 'deployment/native-runtime.json':
                        doc = json.loads(data.decode('utf-8'))
                        doc['components'][0]['image']['digest'] = 'sha256:' + 'd' * 64
                        data = (json.dumps(doc, indent=2) + '\n').encode('utf-8')
                    dst_zf.writestr(info, data)
            proc = subprocess.run(
                ['bash', str(ROOT / 'scripts/verify-magicplatform-bundle.sh'), str(tampered)],
                cwd=ROOT,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(proc.returncode, 0)

    def test_push_with_retry_retries_transient_errors_and_fails_fast_on_auth(self):
        digest = 'sha256:' + 'e' * 64
        sleeps: list[int | float] = []
        responses = [
            subprocess.CompletedProcess(['docker', 'push', 'img:v1'], 1, stdout='unknown blob\n'),
            subprocess.CompletedProcess(['docker', 'push', 'img:v1'], 1, stdout='unexpected EOF\n'),
            subprocess.CompletedProcess(['docker', 'push', 'img:v1'], 0, stdout=f'v1: digest: {digest} size: 123\n'),
        ]
        with mock.patch.object(RELEASE_IMAGES.subprocess, 'run', side_effect=responses) as run_mock:
            got = RELEASE_IMAGES.push_and_capture_digest('img:v1', sleep_fn=sleeps.append)
        self.assertEqual(got, digest)
        self.assertEqual(run_mock.call_count, 3)
        self.assertEqual(sleeps, [3, 6])

        auth_sleeps: list[int | float] = []
        auth_resp = subprocess.CompletedProcess(
            ['docker', 'push', 'img:v1'],
            1,
            stdout='denied: requested access to the resource is denied\n',
        )
        with mock.patch.object(RELEASE_IMAGES.subprocess, 'run', return_value=auth_resp) as run_mock:
            with self.assertRaises(subprocess.CalledProcessError):
                RELEASE_IMAGES.push_with_retry('img:v1', sleep_fn=auth_sleeps.append)
        self.assertEqual(run_mock.call_count, 1)
        self.assertEqual(auth_sleeps, [])

        exhaust_sleeps: list[int | float] = []
        blob_resp = subprocess.CompletedProcess(['docker', 'push', 'img:v1'], 1, stdout='unknown blob\n')
        with mock.patch.object(RELEASE_IMAGES.subprocess, 'run', return_value=blob_resp) as run_mock:
            with self.assertRaises(subprocess.CalledProcessError):
                RELEASE_IMAGES.push_with_retry('img:v1', sleep_fn=exhaust_sleeps.append)
        self.assertEqual(run_mock.call_count, 4)
        self.assertEqual(exhaust_sleeps, [3, 6, 12])

        src = (ROOT / 'scripts/release-images.py').read_text(encoding='utf-8')
        self.assertNotIn("run(['docker', 'push'", src)

    def test_verify_images_integrated_smoke_uses_builtin_config(self):
        verify_images = load_module('verify_images_test', 'scripts/verify-images.py')
        with tempfile.TemporaryDirectory() as tmp:
            var_dir = Path(tmp) / 'var'
            var_dir.mkdir()
            cred_file = Path(tmp) / 'identity-datahub-service'
            cred_file.write_text('{}', encoding='utf-8')
            args = verify_images.build_integrated_docker_args(var_dir, cred_file, '65532:65532')
        self.assertIn('--read-only', args)
        self.assertIn('--cap-drop', args)
        self.assertIn('ALL', args)
        self.assertIn('--tmpfs', args)
        self.assertIn('/tmp:rw,noexec,nosuid,size=64m', args)
        self.assertIn('MAGICDATAHUB_MODE=integrated', args)
        self.assertTrue(any(a.endswith('dst=/opt/magicdatahub/var') for a in args))
        self.assertTrue(any(a.endswith('identity-datahub-service,readonly') for a in args))
        self.assertFalse(any('dst=/opt/magicdatahub/config' in a for a in args))

        src = (ROOT / 'scripts/verify-images.py').read_text(encoding='utf-8')
        for marker in (
            'verify_integrated_profile(image)',
            "'--config', '/opt/magicdatahub/config/integrated/host.toml'",
            "'--check-config'",
            "'/health/ready'",
            "'/datahub/api/v1/capabilities'",
        ):
            self.assertIn(marker, src)

    def test_release_workflow_concurrency_skip_build_and_verify_node_check(self):
        rel_doc = self._load_yaml(ROOT / '.github/workflows/release-images.yml')
        self.assertIsInstance(rel_doc, dict)
        conc = rel_doc['concurrency']
        self.assertIn("'release-images-publish'", conc['group'])
        self.assertIs(conc['cancel-in-progress'], False)

        plan_job = rel_doc['jobs']['plan']
        self.assertIn('skip_build', plan_job['outputs'])
        self.assertEqual(plan_job['steps'][0]['with'].get('fetch-depth'), 0)

        for job_name in ('prepare-extensions', 'build-rust', 'package-and-verify'):
            self.assertEqual(
                rel_doc['jobs'][job_name].get('if'),
                "needs.plan.outputs.skip_build != 'true'",
                job_name,
            )

        verify_doc = self._load_yaml(ROOT / '.github/workflows/verify.yml')
        self.assertIsInstance(verify_doc, dict)
        verify_steps = verify_doc['jobs']['source']['steps']
        self.assertTrue(
            any('make node-check' in (s.get('run') or '') for s in verify_steps),
            'verify.yml must run make node-check',
        )

    def test_stage_vendor_prune_preserves_oracle_libociei_and_prunes_db2_bloat(self):
        with tempfile.TemporaryDirectory() as tmp:
            oracle_dir = Path(tmp) / 'oracle'
            oracle_dir.mkdir()
            keep_oracle = ('libsqora.so.23.1', 'libociei.so')
            drop_oracle = (
                'ojdbc11.jar',
                'ucp11.jar',
                'xstreams.jar',
                'libocijdbc23.so',
                'libocci.so.23.1',
                'adrci',
                'genezi',
                'uidrvci',
                'odbc_update_ini.sh',
                'BASIC_LICENSE',
                'ODBC_README',
                'ODBC_THIRD_PARTY_LICENSES',
            )
            for name in (*keep_oracle, *drop_oracle):
                (oracle_dir / name).write_bytes(b'x')
            STAGE.prune_vendor_tree('oracle', oracle_dir)
            for name in keep_oracle:
                self.assertTrue((oracle_dir / name).is_file(), name)
            for name in drop_oracle:
                self.assertFalse((oracle_dir / name).exists(), name)

            db2_dir = Path(tmp) / 'clidriver'
            for rel in ('lib/libdb2.so', 'include/sqlcli.h', 'license/en.txt', 'bin/db2cli'):
                target = db2_dir / rel
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(b'x')
            STAGE.prune_vendor_tree('db2', db2_dir)
            self.assertTrue((db2_dir / 'lib/libdb2.so').is_file())
            for subdir in ('include', 'license', 'bin'):
                self.assertFalse((db2_dir / subdir).exists(), subdir)

    def test_strip_elf_artifacts_preserves_duckdb_footer_and_archives_symbols(self):
        strip_mod = load_module('strip_elf_artifacts', 'scripts/strip-elf-artifacts.py')
        sample_elf = next((Path(p) for p in ('/usr/bin/env', '/bin/true') if Path(p).is_file()), None)
        self.assertIsNotNone(sample_elf)
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            src_ext = tmp_dir / 'sample.duckdb_extension'
            dst_ext = tmp_dir / 'stripped.duckdb_extension'
            sym_dir = tmp_dir / 'symbols'
            sym_dir.mkdir()
            footer = b'\x00' * 32 + b'duckdb_signature' + b'tail-534'
            src_ext.write_bytes(sample_elf.read_bytes() + footer)
            _, _, build_id, footer_len = strip_mod.strip_one(src_ext, dst_ext, sym_dir)
            self.assertEqual(footer_len, len(footer))
            self.assertTrue(dst_ext.read_bytes().endswith(footer))
            if build_id:
                debug_file = sym_dir / '.build-id' / build_id[:2] / f'{build_id[2:]}.debug'
                self.assertTrue(debug_file.is_file(), debug_file)
                self.assertIn(build_id, (sym_dir / 'symbols.manifest').read_text(encoding='utf-8'))

            src_bin = tmp_dir / 'svc'
            dst_bin = tmp_dir / 'svc.stripped'
            src_bin.write_bytes(sample_elf.read_bytes())
            BUILD_IMAGES.strip_binary(src_bin, dst_bin, sym_dir)
            self.assertTrue(dst_bin.is_file())

    def test_extension_release_template_debug_symbols_tar_has_no_duplicates(self):
        tpl_path = ROOT / 'docker/templates/duckdb-extension-release.yml'
        doc = self._load_yaml(tpl_path)
        self.assertIsInstance(doc, dict)
        steps = doc['jobs']['build-and-release']['steps']
        pkg_step = next(s for s in steps if s.get('id') == 'pkg')
        run_block = pkg_step['run']
        marker = "python3 - <<'PY'\n"
        self.assertIn(marker, run_block)
        py_script = textwrap.dedent(run_block.split(marker, 1)[1].rsplit('\nPY', 1)[0])
        self.assertIn('recursive=False', py_script)

        start = py_script.index('def normalize_tarinfo(')
        end = py_script.index('\nraw_asset = ', start)
        snippet = py_script[start:end]

        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            dist_dir = tmp_dir / 'dist'
            dbg_dir = dist_dir / 'debug-symbols'
            dbg_file = dbg_dir / '.build-id/ab/cdef0123.debug'
            dbg_file.parent.mkdir(parents=True, exist_ok=True)
            dbg_bytes = b'debug-dwarf-payload'
            dbg_file.write_bytes(dbg_bytes)
            manifest_bytes = b'ext.duckdb_extension abcdef0123 .build-id/ab/cdef0123.debug\n'
            (dbg_dir / 'symbols.manifest').write_bytes(manifest_bytes)

            ns = {
                'dist_dir': dist_dir,
                'dbg_dir': dbg_dir,
                'ext_name': 'sample_ext',
                'gzip': gzip,
                'tarfile': tarfile,
            }
            exec(compile(snippet, str(tpl_path), 'exec'), ns)
            dbg_asset = ns['dbg_asset']
            self.assertTrue(dbg_asset.is_file())

            with tarfile.open(dbg_asset, 'r:gz') as tf:
                members = tf.getmembers()
                names = [m.name for m in members]
                self.assertEqual(len(names), len(set(names)), f'duplicate tar members: {names}')
                self.assertEqual(names, ['.build-id/ab/cdef0123.debug', 'symbols.manifest'])
                for member in members:
                    self.assertEqual(member.mtime, 0, member.name)
                    self.assertEqual(member.uid, 0, member.name)
                    self.assertEqual(member.gid, 0, member.name)
                self.assertEqual(tf.extractfile('.build-id/ab/cdef0123.debug').read(), dbg_bytes)
                self.assertEqual(tf.extractfile('symbols.manifest').read(), manifest_bytes)

            tar_bin = shutil.which('tar')
            if tar_bin:
                extract_dir = tmp_dir / 'extracted'
                extract_dir.mkdir()
                subprocess.run([tar_bin, '-xkz', '-f', str(dbg_asset), '-C', str(extract_dir)], check=True)
                self.assertEqual((extract_dir / '.build-id/ab/cdef0123.debug').read_bytes(), dbg_bytes)
                self.assertEqual((extract_dir / 'symbols.manifest').read_bytes(), manifest_bytes)


if __name__ == '__main__':
    unittest.main()
