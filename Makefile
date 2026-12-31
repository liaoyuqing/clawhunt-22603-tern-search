# Tern search-kernel task harness.
SHELL := /bin/sh
PY := python
CARGO := cargo
ARM ?= reference
PATCH ?=
.PHONY: up req grade mutants lint test fmt-check audit unsafe-check clean
up:
	@echo "[up] environment ready"
req:
	@$(PY) scripts/print_req.py $(REQ)
grade:
	@$(PY) scripts/grade.py --arm $(ARM) $(if $(PATCH),--patch $(PATCH),) --out evidence/grade.json
mutants:
	@$(PY) scripts/mutants.py
lint:
	@cd environment/workspace && $(CARGO) clippy --offline --locked -- -D warnings
test:
	@cd environment/workspace && $(CARGO) test --offline --locked
fmt-check:
	@cd environment/workspace && $(CARGO) fmt --check
audit:
	@$(PY) scripts/audit.py
unsafe-check:
	@grep -rn 'unsafe ' environment/workspace/src/engine/rt.rs || echo 'no unsafe blocks'
clean:
	@rm -rf build
