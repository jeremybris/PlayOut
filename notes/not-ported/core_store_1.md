# core:store:1 (src/main/store)

## BigInt values in store files
- Original: upstream/src/main/store/json-store.ts (`serialize`), json-store.test.ts ("writes a BigInt as its decimal string")
- What it does: when a JavaScript BigInt (a 64-bit id that slipped into the data) is in a store's document, it is written to the JSON file as its decimal string instead of making `JSON.stringify` throw.
- Why it cannot be Rust: BigInt is a JavaScript runtime type; no Rust value is one. The stores are typed (64-bit ids are `String`s in the shared types) and serde writes an integer as the number it is, so there is nothing for the replacer to catch.
- What the Rust port does instead: left out (`serialize` in crates/playout-core/src/store/json_store.rs has a PORT-NOTE); the rest of that test (a failed write reaches the error sink) is ported.
