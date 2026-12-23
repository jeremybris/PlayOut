# ui:screens/game_detail:2 (GameDetail.tsx, GameEditSheet.tsx and its test)

Nothing left out. The tests of the list under the Genres & Tags search box run in a window whose page is played by
`game_edit_sheet_tests/page.rs` (`Page::with_document`): as in jsdom, nothing is laid out.
