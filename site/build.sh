#!/usr/bin/env sh
# Makes the parts of the page that are not in the repository: dugum for the browser, and the
# database that it opens there. To look at the page: python3 -m http.server -d site
set -eu
cd "$(dirname "$0")/.."
rustup target add wasm32-wasip1
# Long queries need more than the stack of 1 MB that WebAssembly has otherwise.
CARGO_PROFILE_RELEASE_OPT_LEVEL=s RUSTFLAGS="-C link-arg=-zstack-size=16777216" cargo build --release --locked --target wasm32-wasip1
cp target/wasm32-wasip1/release/dugum.wasm site/dugum.wasm
rm -f site/knots.db
cargo run --release --locked --quiet -- site/knots.db < site/knots.cypher
cargo run --release --locked --quiet -- site/knots.db --compact
