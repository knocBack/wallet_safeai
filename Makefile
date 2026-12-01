CARGO ?= cargo
PYTHON ?= python3
LOAD_URL ?= http://127.0.0.1:3000

.PHONY: run test load

run:
	$(CARGO) run --locked

test:
	$(CARGO) fmt --check
	$(CARGO) clippy --locked --all-targets -- -D warnings
	$(CARGO) clippy --locked --all-targets --all-features -- -D warnings
	$(CARGO) test --locked
	$(CARGO) test --locked --features fault-injection --test crash checkpoint

load:
	$(PYTHON) scripts/load.py --base-url "$(LOAD_URL)"
