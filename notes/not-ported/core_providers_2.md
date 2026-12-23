## GOG registry test: an entry whose values throw, and one whose values are null
- Original: upstream/src/main/providers/gog.test.ts ("never throws out of the mapping for broken entries")
- What it does: hands `gogGamesFromRegistry` a registry key whose `values` getter throws (expecting the warning
  `gog: 8: boom, skipped`) and one whose `values` is `null` cast to the record type.
- Why it cannot be Rust: a `RegistryKey` is a typed struct; its `values` can neither throw when read nor be null, so
  neither object can be built.
- What the Rust port does instead: the test keeps the valid entry and the entry without values (an empty map, same
  expected warning); the throwing entry is left out. `gog_games_from_registry` has no catch, because mapping one key
  has no failing step.

## Galaxy hidden games: the `node:sqlite` runtime guard
- Original: upstream/src/main/providers/gog-galaxy-hidden.ts (`loadSqlite`)
- What it does: imports Node's built-in `node:sqlite` at run time and answers "unknown" with a warning when that Node
  build has none.
- Why it cannot be Rust: there is no optional runtime module; SQLite is compiled into the program (`rusqlite`,
  bundled).
- What the Rust port does instead: left out (the database is always readable by the program itself).
