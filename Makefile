.PHONY: check test lint format

check: lint test

test:
	cargo test --locked

lint:
	cargo fmt --check
	cargo clippy --locked --all-targets -- -D warnings
	sh -n build.sh

format:
	cargo fmt
