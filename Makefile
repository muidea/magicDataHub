.PHONY: all fmt fmt-check clippy test test-lib web-test csp-check node-check py-test magicplatform-bundle clean

all: fmt-check clippy test-lib node-check py-test

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all -- --check

clippy:
	cargo clippy --workspace --all-targets -- -D warnings

test: test-lib

test-lib:
	cargo test --workspace --lib

web-test:
	node --check crates/datahub-web/web/shell.js
	node --check crates/datahub-mqtt/web/mqtt.js
	node --test crates/datahub-web/web/test/*.test.mjs

csp-check:
	@echo "Scanning crates/datahub-web/web/ and crates/datahub-mqtt/web/mqtt.js for zero-inline CSP compliance..."
	@python3 -c 'import pathlib, re, sys; base=pathlib.Path("crates/datahub-web/web"); rules=[("inline-event",re.compile(r"(?<![a-zA-Z0-9_-])on[a-zA-Z]+\s*=",re.I)),("javascript-url",re.compile(r"javascript\s*:",re.I)),("inline-style-attr",re.compile(r"(?<![a-zA-Z0-9_-])style\s*=",re.I)),("style-tag",re.compile(r"<style\b",re.I)),("inline-script",re.compile(r"<script\b(?![^>]*\bsrc\s*=)",re.I)),("dom-html",re.compile(r"\.(?:innerHTML|outerHTML)\s*=|insertAdjacentHTML\s*\(",re.I)),("style-prop",re.compile(r"\.\s*style\s*\.",re.I)),("setAttribute-style",re.compile(r"setAttribute\s*\(\s*[\x22\x27]style[\x22\x27]",re.I))]; files=[base/n for n in ("index.html","shell.js","style.css")]+[pathlib.Path("crates/datahub-mqtt/web/mqtt.js")]; hits=[f"{p}:{t.count(chr(10),0,m.start())+1}: {n}" for p in files for t in [p.read_text(encoding="utf-8")] for n,rx in rules for m in rx.finditer(t)]; (print("\n".join(hits), file=sys.stderr), sys.exit(1)) if hits else print("datahub web zero-inline CSP scan passed.")'

node-check: csp-check web-test

py-test:
	PYTHONDONTWRITEBYTECODE=1 python3 -B -m unittest discover -s tests -p test_contract_evidence.py -v
	PYTHONDONTWRITEBYTECODE=1 python3 -B -m unittest discover -s tests -p test_source_organization.py -v
	PYTHONDONTWRITEBYTECODE=1 python3 -B -m unittest discover -s tests -p test_release_pipeline.py -v

magicplatform-bundle:
	OUT_DIR=$${OUT_DIR:-dist} ./scripts/package-magicplatform-bundle.sh

clean:
	rm -rf ./dist/
