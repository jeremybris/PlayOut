## Reading the page for the right stick's scroll target (DOM-JS)
- Original: upstream/src/renderer/src/input/stickScroll.ts (`stickScrollTarget`)
- What it does: walks every element of the top dialog (or the page), reading sizes and computed styles, to find the box the right stick scrolls.
- Why it cannot be Rust: the elements live in the WebView; reading hundreds of them one message at a time would mix several moments of the page.
- What the Rust port does instead: one marked `// DOM-JS:` script (`READ_SCENE_JS` in input/stick_scroll.rs) only collects the readings; the choice itself is Rust (`stick_scroll_target_in`) and is tested.

## Tests that watched calls on DOM elements
- Original: upstream/src/renderer/src/input/keyboard.test.ts (`onWindowBlurReleaseText`), input/stickScroll.test.ts (jsdom)
- What it does: checks that `blur()` is called on a fake text field and not on a slider; builds jsdom elements and checks which one scrolls.
- Why it cannot be Rust: unit tests have no page, and the decision which element is active is made in the page.
- What the Rust port does instead: the keyboard test checks the text-field rule (`is_editable`) and that the selector sent to the page names the same input types, not the `blur()` itself; the scroll tests state the readings the page would send for the same elements.
