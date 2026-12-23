## CoverMenu.test.tsx: the page query for the grid's cards

- Original: `src/renderer/src/components/CoverMenu.test.tsx`, "closes and focuses the next card when the game leaves
  the Library view it is narrowed by"
- What it does: puts two elements with `data-card-key` in the jsdom document, removes the game from the filter the
  Library is narrowed by, and checks that the registered card focuser was asked for the second card.
- Why it cannot be Rust: unit tests have no page (`dom` reads answer `None`), so there is no document to hold the cards.
- What the Rust port does instead: the test gives the menu the card keys the page would have answered
  (`cover_menu::TEST_CARD_KEYS`) and checks everything the original did, the focused neighbour included. Only the
  selector query itself (`grid_card_keys`) is not covered by a test.
