.PHONY: prepare check test build update clean

CARGO_FLAGS := --release --locked

prepare:
	cargo +nightly fmt
	cargo clippy $(CARGO_FLAGS) --fix --all-targets --allow-dirty --allow-no-vcs -- -D warnings
	cargo check $(CARGO_FLAGS)

check:
	cargo +nightly fmt --check
	cargo clippy $(CARGO_FLAGS) --all-targets -- -D warnings
	cargo check $(CARGO_FLAGS)

test:
	cargo test $(CARGO_FLAGS)

build:
	cargo build $(CARGO_FLAGS)
	ls -lh target/release/cctrail

update: # dependencies, then the bundled prices from a models.dev checkout in 3rd/
	cargo upgrade -i
	uv run scripts/pricing-history.py

clean:
	cargo clean

.PHONY: dist compare bench

UNIX := aarch64-apple-darwin x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu
WINDOWS := x86_64-pc-windows-gnu

dist: # the release archives in target/distrib, for CI (vladkens/actions/rust-build)
	cargo install --locked cargo-solo@0.2.0
	cargo solo build --profile dist --locked $(addprefix --target ,$(UNIX) $(WINDOWS))
	rm -rf target/distrib && mkdir -p target/distrib
	for t in $(UNIX); do \
	  tar czf target/distrib/cctrail-dev-$$t.tar.gz readme.md LICENSE -C target/$$t/dist cctrail || exit 1; \
	done
	zip -jq target/distrib/cctrail-dev-$(WINDOWS).zip readme.md LICENSE target/$(WINDOWS)/dist/cctrail.exe

compare: build # the numbers against a reference build on the local history: REF=<main's binary>
	uv run scripts/compare.py --ref "$(REF)"

bench: build # warm runs over the full local history: reads all of it, only for speed work
	CCTRAIL_NO_UPDATE=1 hyperfine --warmup 1 --runs 10 --output null \
		'target/release/cctrail --by dir --json'
