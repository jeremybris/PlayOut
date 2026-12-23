# Not ported: screens/Library (Library, LibraryGrid, SettingsTab)

All of the screens' own code is ported. What follows is about two test files.

## The stand-in for the Settings panel in Library.power.test.tsx and Library.downloads.test.tsx
- Original: `vi.mock('../Settings', ..)`, a `SettingsPanel` that is one button.
- What it does: keeps the Settings sections, which need data, out of the Library's tests.
- Why it cannot be Rust: a module cannot be replaced at run time.
- What the Rust port does instead: the tests render the real Settings panel, with the in-memory API's data.
