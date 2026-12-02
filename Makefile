# Build entry points (plain Makefile; no hidden tool configuration).
.PHONY: build test musl

build: ## Native release build
	cargo build --release

test: ## Run all tests (integration tests soft-skip without fixtures)
	cargo test

musl: ## Cross-build the static Linux binary used on the data hosts
	CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld cargo build --release --target x86_64-unknown-linux-musl
