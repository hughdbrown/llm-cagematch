# llm-cagematch tasks. Run `just` to list them.

# List recipes
default:
    @just --list

# Run all tests
test:
    cargo test

# Check formatting and lints (warnings fail)
lint:
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings

# Format the code
fmt:
    cargo fmt

# Build an optimized binary at target/release/llm-cagematch
build:
    cargo build --release

# Lint, test, then install llm-cagematch into ~/.cargo/bin
deploy: lint test
    cargo install --path . --locked

# Remove the installed binary
undeploy:
    cargo uninstall llm-cagematch
