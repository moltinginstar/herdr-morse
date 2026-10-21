.PHONY: check test lint format

check: lint test

test:
	cargo test --locked

lint:
	cargo fmt --check
	cargo clippy --locked --all-targets -- -D warnings
	sh -n build.sh
	test "$$(sh build.sh --source-hash)" = "$$(cat prebuilt/SOURCE.sha256)"

format:
	cargo fmt
