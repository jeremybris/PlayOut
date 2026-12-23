# UI_PORTING.md: the rule book for porting the renderer to Dioxus 0.7

Read `PORTING.md` (workspace root) first: its rules (one Rust file per TS file, names, `// PORT-NOTE:`,
`// NOT-PORTED:`, tests, no IPC) all apply. This document adds what is specific to `crates/playout-ui`: for every
React / TypeScript idiom of `upstream/src/renderer/src`, the one Dioxus 0.7 form to write instead.

Everything here was checked against the Dioxus 0.7.10 sources and is compiled, and where it touches the page run in
a real WebView, by:

- `src/idioms_tests.rs`: the rsx idioms of this document, rendered headless;
- `examples/dom_smoke.rs`: `cargo run -p playout-ui --example dom_smoke` exercises `dom`, `portal`, `styles`,
  `assets` in a real window (25 checks, exit code 0).

If something you need is not covered, do not invent a second way: use the closest rule, and add a `// PORT-NOTE:`.

## 0. The ten rules that matter most

1. **Same DOM, same class names.** The CSS is the original, unedited. Elements, nesting, `class`, `data-*`, `role`,
   `aria-*` are identical to the TSX. Drop `import './x.css'` lines (section 15).
2. **Keep React's model.** A component function re-runs; effects have explicit dependency tuples and return their
   cleanup. Use `react::use_effect_with`, never Dioxus' auto-tracking `use_effect` / `use_memo` / `use_resource`
   (section 4).
3. **No JavaScript.** Never call `document::eval` and never write a `<script>`. The DOM is reached through
   `crate::dom` (section 9). The only exception is the marked `// DOM-JS:` escape hatch.
4. **DOM reads are `async`, DOM writes are fire-and-forget.** The UI code runs natively; the DOM lives in the
   WebView. A read is `node.rect().await` and answers `Option`.
5. **Module-level state is per window.** A TS module-level `let`/`const` holding state becomes
   `static X: WindowLocal<...>`; a zustand store becomes `static X_STORE: StoreApi<...>`. Never a plain
   `static Mutex`, `OnceLock`, `thread_local!` or `GlobalSignal` for UI state (section 7).
6. **Module-level side effects become `pub fn init()`** (section 7.4), called once per window from `entry`.
7. **The API is `api()`** (`crate::api::client::api`, i.e. `crate::api_ctx::api`): `api().get_settings().await`.
   Events: `api_ctx::on(..)` / `use_api_event(..)` (section 10).
8. **Never hold a borrow across `.await` or across a call that can re-enter** (`signal.write()`, `RefCell`
   borrows, `WindowLocal::with_mut`): take the value out, drop the guard, then await / call (section 17).
9. **Hooks are called unconditionally, in the same order, at the top of the component**, exactly like React.
10. **Timers and detached tasks outlive the component, like in JS.** Clear them in the effect cleanup where the
    TypeScript did, and never write a component's signal from a timer that was not cleared (section 11).

## 1. Where things are

| Module (`playout_ui::`) | What it replaces |
| --- | --- |
| `react` | React's hooks contract: `use_effect_with`, `use_mount`, `use_layout_effect_with`, `use_memo_with`, `use_ref`, `use_latest`, `use_id`, `use_unmount`, `set_if_changed`, `Unsubscribe`, `cx!` |
| `store` | zustand: `create`, `StoreApi`, `Shared` |
| `window_local` | module-level variables: `WindowLocal<T>` |
| `rt` | `setTimeout`, `setInterval`, `queueMicrotask`, un-awaited promises, `Date.now()`, `performance.now()` |
| `dom` | `ref.current.*`, `window` / `document` listeners, `ResizeObserver`, `matchMedia`, `requestAnimationFrame`, `navigator.getGamepads()` |
| `portal` | `createPortal(children, document.body)` |
| `api_ctx` | `window.playout`, `api.on(event, listener)` |
| `page` | `window.location.search` |
| `styles` | the CSS imports (embedded, in load order) and `index.html` |
| `assets` | bundled images (`import.meta.glob`), `media://` URLs |
| `boot` | what a window gets before its first render (`WindowBoot`, `use_boot`) |
| `spatial` | `@noriginmedia/norigin-spatial-navigation` (section 13) |
| `icons` | `lucide-react`, `simple-icons` (section 14) |
| `testing` (tests only) | vitest + fake timers: `ui_test`, `advance`, `settle` |

Imports at the top of a ported component file:

```rust
use dioxus::prelude::*;
use crate::react::*;          // use_effect_with, use_mount, use_ref, Unsubscribe, set_if_changed, ...
use crate::cx;                // the class-name macro
use crate::dom::{self, use_node_ref, NodeRef};
```

`dioxus::prelude::*` also exports `use_effect`, `use_memo`, `use_resource`, `use_store`, `Store`: **do not use
them** (rule 2; `use_store` is Dioxus' own store, not ours).

## 2. Files and names

- `FooBar.tsx` -> `foo_bar.rs`; `export function FooBar` -> `#[component] pub fn FooBar`.
- `useThing.ts` -> `use_thing.rs`; `export function useThing` -> `pub fn use_thing`.
- `export default function App` -> `#[component] pub fn App` (the import site names it explicitly).
- Non-exported helpers and components stay private (`fn`), in the same order as in the TS file.
- A TS file exporting several components keeps them all in its one Rust file.
- `index.ts` barrels -> `mod.rs` with `pub use`.
- Constants: `const CARD_HOVER_MS = 60` -> `pub const CARD_HOVER_MS: u64 = 60;`.
- String-literal unions (`'primary' | 'ghost'`) -> an enum with `as_str()` when the type is declared in the TS;
  keep the literal strings for class names (`format!("btn--{}", variant.as_str())`).

## 3. Components and props

### 3.1 Function component

```tsx
export function Spinner({ size = 24, label }: { size?: number; label?: string }): ReactElement {
  return <div className="spinner" style={{ width: size }} aria-label={label} />
}
```

```rust
#[component]
pub fn Spinner(#[props(default = 24.0)] size: f64, #[props(default)] label: Option<String>) -> Element {
    rsx! {
        div { class: "spinner", width: "{size}px", aria_label: label }
    }
}
```

- Required prop: a plain argument. Optional prop (`x?: T`): `#[props(default)] x: Option<T>`. Optional with a
  default value (`x = 3`): `#[props(default = 3)] x: i32`. `boolean` flags: `#[props(default)] x: bool`.
- An `Option<T>` prop accepts `x: value` and `x: Some(value)` at the call site; pass `None` by leaving it out.
- `string` props: `String`. Add `#[props(into)]` when call sites mostly pass literals (`label: "Play"`).
- Every prop type must be `Clone + PartialEq`. Large data: `Rc<T>` / `store::Shared<T>` / `Vec<T>` of `PartialEq`
  items. Closures: `EventHandler<T>` / `Callback<A, R>` (3.3), never `Box<dyn Fn>`.

### 3.2 Exported props interface

When the TS exports the props type (`export interface ButtonProps`) or the component has more than about five
props, keep the struct, with the same name, and take it as the single parameter **named `props`**:

```rust
#[derive(Props, Clone, PartialEq)]
pub struct ButtonProps {
    pub label: String,
    #[props(default)]
    pub variant: ButtonVariant,
    #[props(default)]
    pub disabled: bool,
    #[props(default)]
    pub class: Option<String>,          // `className?: string` is always named `class`
    #[props(default)]
    pub on_press: Option<EventHandler<()>>,
    pub children: Element,              // `children?: ReactNode`; leave out when the TS has no children
}

#[component]
pub fn Button(props: ButtonProps) -> Element { ... }
```

Prop names are snake_case (`onPress` -> `on_press`, `focusKey` -> `focus_key`, `className` -> `class`).

### 3.3 Callbacks

| TS prop | Rust prop | call |
| --- | --- | --- |
| `onPress: () => void` | `on_press: EventHandler<()>` | `on_press.call(())` |
| `onPress?: () => void` | `#[props(default)] on_press: Option<EventHandler<()>>` | `if let Some(f) = on_press { f.call(()) }` |
| `onChange: (value: string) => void` | `on_change: EventHandler<String>` | `on_change.call(value)` |
| `onMove: (a: A, b: B) => void` | `on_move: EventHandler<(A, B)>` | `on_move.call((a, b))` |
| `canDrop: (id: string) => boolean` | `can_drop: Callback<String, bool>` | `can_drop.call(id)` |

At the call site a closure is enough: `on_press: move |_| close()`, `on_change: move |value: String| text.set(value)`.
`EventHandler` / `Callback` are `Copy`: capture them in several closures freely. To pass a handler you received on
to a child or to an element, pass it as it is: `onclick: props.on_click` / `on_press: props.on_press`.

### 3.4 Children, fragments, render props

- `children: ReactNode` -> `children: Element`, rendered with `{children}` (`{props.children}`).
- `<>...</>` -> list the nodes side by side inside `rsx! { ... }` (rsx is a fragment).
- `return null` -> `return rsx! {};` (or `VNode::empty()`).
- A node prop (`icon?: ReactNode`) -> `#[props(default)] icon: Option<Element>`, rendered with `{icon}`; pass
  `icon: rsx! { Plus {} }`.
- A render prop (`renderItem: (item) => ReactNode`) -> `render_item: Callback<Item, Element>`, rendered with
  `{render_item.call(item)}`.
- `React.memo(Foo)`: nothing to do. A Dioxus component already re-renders only when its props changed
  (`PartialEq`), a signal it read changed, or a store selection it made changed. `memo(Foo, areEqual)`:
  `impl PartialEq for FooProps` by hand with that comparison.
- `forwardRef` (not used by the renderer): pass a `NodeRef` prop.
- `useImperativeHandle`, `Suspense`, error boundaries: not used by the renderer.

## 4. Hooks

Hooks are Rust functions named `use_*`; the same rules as React's apply (top level, same order, never in a branch
or a loop, never after an early `return`). When the TS returns early before a hook could run (it cannot, in valid
React), keep the hooks first and the early return after them, as the TS has them.

### 4.1 useState

```tsx
const [open, setOpen] = useState(false)
const [items, setItems] = useState<string[]>(() => load())
setOpen(true); setOpen((o) => !o); setItems((list) => [...list, x])
```

```rust
let mut open = use_signal(|| false);
let mut items = use_signal(load);                 // always lazy: the closure runs once
open.set(true); open.toggle(); items.write().push(x);   // or items.with_mut(|list| list.push(x))
```

- Read: `open()` (a `Copy`/`Clone` of the value) or `items.read()` (a borrow; see section 17). In rsx:
  `if open() { ... }`, `"{count}"`.
- A `Signal` is `Copy`: move it into any number of closures. It always shows the latest value (there are no stale
  closures over state), so "latest value" refs that only existed to dodge stale state are not needed for signals.
- React skips the re-render when the new state is equal; Dioxus does not. **In an effect, a subscription, a
  listener or a measurement callback, write with `set_if_changed(&mut signal, value)`**; a plain `.set()` there
  can render forever (`useEffect(() => setSize(measure()))`).
- Reading a signal during render subscribes the component to it; that is how it re-renders. Reading it in an
  event handler or effect body subscribes nothing.
- State that was derived inline (`const visible = items.filter(...)`) stays a plain `let` computed on every render.

`useReducer` (not used by the renderer): `use_signal` plus a `fn reduce(state: &mut S, action: A)`.

### 4.2 useRef (a mutable box)

```tsx
const timer = useRef<ReturnType<typeof setTimeout> | null>(null)
timer.current = setTimeout(...);  if (timer.current) clearTimeout(timer.current)
```

```rust
let mut timer = use_ref(|| None::<Timer>);        // CopyValue<Option<Timer>>: writing it never re-renders
timer.set(Some(rt::set_timeout(..)));  rt::clear_timeout(timer.take());
```

`CopyValue` API: `.set(v)`, `.read()`, `.write()`, `.cloned()`, `()` (clone), `.take()` (for `Default` types),
`.with_mut(|v| ..)`, `.peek()`.

The "latest props" pattern:

```tsx
const latest = useRef(options); useEffect(() => { latest.current = options })
```

```rust
let latest = use_latest(options.clone());         // CopyValue<Options>, refreshed on every render
// later, in a closure:  let current = latest.read();
```

### 4.3 useRef (a DOM element)

```tsx
const ref = useRef<HTMLDivElement>(null)
<div ref={ref} className="row" />
ref.current?.scrollIntoView({ block: 'nearest' })
```

```rust
let node = use_node_ref();                        // dom::NodeRef, Copy
rsx! { div { "data-ref": "{node}", class: "row" } }
node.scroll_into_view(ScrollIntoViewOptions { block: ScrollLogicalPosition::Nearest, ..Default::default() });
```

- The element carries the ref as its `data-ref` attribute. One element, one `data-ref`: when a hook gives you a
  ref for the element (`use_focusable`, `use_focusable_control`, `use_focus_layer`: their `node`), use that one for
  your own measurements too, as the TS used the hook's `ref`.
- `ref.current === null` checks disappear: an operation on an element that is not in the page does nothing, a read
  answers `None`.
- A ref passed as a prop / argument is a `NodeRef`.
- Callback refs (`ref={(el) => ...}`): `use_mount` + the `NodeRef`.
- Do not use Dioxus' `onmounted` / `MountedData` (it cannot do what `dom` does and would be a second way).

### 4.4 useEffect

```tsx
useEffect(() => {
  const off = api.on('library:changed', refresh)
  const timer = setInterval(tick, 1000)
  return () => { off(); clearInterval(timer) }
}, [gameId, open])
```

```rust
use_effect_with((game_id.clone(), open()), move |(game_id, open)| {
    let off = api_ctx::on(PlayOutEventName::LibraryChanged, move |_| refresh());
    let timer = rt::set_interval(1000, tick);
    move || { off(); rt::clear_interval(timer); }
});
```

- **Dependencies are values**, in a tuple, evaluated during render: `[gameId, open]` -> `(game_id.clone(), open())`.
  A signal in the list is read (`open()`), never passed as the handle (a handle never changes). `[]` -> use
  `use_mount`. One dependency: `use_effect_with(x, |x| ..)`. Functions and store actions that were listed only to
  satisfy the linter (`[refresh]`, `[setTab]`) are left out when they are stable in Rust (free functions, store
  methods, `Callback`s, signals).
- The effect receives the dependencies by reference (the values of the render that queued it).
- **Cleanup** is the return value: nothing (`()`), a closure, an `Unsubscribe`, or an `Option` of those. An effect
  with early returns must return the same type on every path: use `no_cleanup()` and `cleanup(move || ..)`:

  ```rust
  use_effect_with(open(), move |open| {
      if !*open { return no_cleanup(); }
      let off = dom::listen(..);
      cleanup(move || off())
  });
  ```
- `useEffect(f, [])` -> `use_mount(move || { ...; cleanup })`. `useEffect(f)` with no array ->
  `use_effect_every_render(..)`. `useEffect(() => () => stop(), [])` -> `use_unmount(move || stop())`.
- Effects run after the render is in the page (the DOM is there). Order differs from React in one way: a parent's
  effects run **before** its children's. Code that relied on children-first (rare; a child registering itself for a
  parent's mount effect) needs a `// PORT-NOTE:` and usually a `rt::queue_microtask` in the parent.
- Dependencies compare with `PartialEq` (React: `Object.is`). For a value whose *identity* was the trigger (an
  array recreated by the store), use `store::Shared<T>`.
- An `async` effect body: start a task (section 11).

### 4.5 useLayoutEffect

`use_layout_effect_with(deps, f)` / `use_layout_mount(f)`: same contract as `use_effect_with`. There is **no
before-paint guarantee** (the page may paint between the render and the effect; see `notes/not-ported`). When the
TS relied on it (measure, then position, with no visible jump):

- do the measure-and-write in one `dom::Batch` (one task in the page, no paint in between), and
- render the element invisible until measured when a wrong first frame would show (`visibility: hidden` until the
  measured signal is set), noting it with `// PORT-NOTE:`.

### 4.6 useMemo, useCallback

```tsx
const sorted = useMemo(() => sortGames(games, order), [games, order])
const onKey = useCallback((e) => { ... }, [a, b])
```

```rust
let sorted = use_memo_with((games.clone(), order), |(games, order)| sort_games(games, *order));
let on_key = move |evt: KeyboardEvent| { ... };            // usually: just a closure
```

- `use_memo_with` returns the value (cloned from the cache: make expensive results `Rc<..>` / `Shared<..>`). For a
  cheap computation, drop the memo and compute inline.
- `useCallback`: a closure created during render sees the current props and signals, so a plain closure is right
  when it is only used in this render's rsx. When the function must have a stable identity that survives renders
  (it is stored by a listener, a timer, a store, or passed where identity matters), use
  `let on_key = use_callback(move |evt: KeyboardEvent| { ... });`: a `Copy` `Callback` that always runs the latest
  closure (so it needs no dependency list). Call it with `on_key.call(evt)` or `on_key(evt)`.

### 4.7 useContext

```tsx
const TrackContext = createContext<RowTrack | null>(null)
<TrackContext.Provider value={track}>{children}</TrackContext.Provider>
const track = useContext(TrackContext)
```

```rust
#[derive(Clone, PartialEq)]
pub struct TrackContext(pub Option<RowTrack>);              // one newtype per React context

// provider component (the value may change between renders):
let mut ctx = use_context_provider(|| Signal::new(TrackContext(None)));
set_if_changed(&mut ctx, TrackContext(Some(track.clone())));
rsx! { {children} }

// consumer:
let track = try_use_context::<Signal<TrackContext>>().and_then(|ctx| ctx.read().0.clone());
```

- A context whose value never changes after mount: provide the value itself
  (`use_context_provider(|| value)`, `use_context::<T>()`).
- `try_use_context` returns `None` outside any provider (the `createContext` default): map that to the default.
- Contexts flow down the Dioxus tree, including through `Portal` (section 12).

### 4.8 Custom hooks

`export function useThing(a: A): R` -> `pub fn use_thing(a: A) -> R`, built from the hooks above, in the same
order. Return a struct (same field names, snake_case) where the TS returned an object, a tuple for a tuple.
A returned function is a `Callback<A, R>` made with `use_callback` (so the result is `Copy` and stable), or a
method on the returned struct.

### 4.9 useId, useSyncExternalStore

- `useId()` -> `use_id()` (a `String`, unique in the window, stable for the component's life).
- `useSyncExternalStore(subscribe, getSnapshot)` ->

  ```rust
  let mut snapshot = use_signal(get_snapshot);
  use_mount(move || subscribe(move || { set_if_changed(&mut snapshot, get_snapshot()); }));
  ```

## 5. rsx

### 5.1 Elements and attributes

| TSX | rsx |
| --- | --- |
| `className="a b"` | `class: "a b"` |
| `className={cx('btn', focused && 'is-focused', className)}` | `class: cx!("btn", focused.then_some("is-focused"), props.class)` |
| `id`, `role`, `title`, `src`, `alt`, `href`, `value`, `placeholder` | same name |
| `htmlFor`, `type`, `loop`, `as` | `r#for`, `r#type`, `r#loop`, `r#as` |
| `tabIndex={-1}` | `tabindex: "-1"` |
| `aria-label={x}`, `aria-hidden` | `aria_label: x`, `aria_hidden: "true"` |
| `data-state={s}` | `"data-state": s` (quoted name; any attribute can be written this way) |
| `data-focused={focused ? 'true' : undefined}` | `"data-focused": focused.then_some("true")` (`None` omits the attribute) |
| `disabled={busy}` | `disabled: busy` (`false` omits it) |
| `draggable={false}` | `draggable: "false"` |
| `{...props}` on an element | `..props` where `props: Vec<Attribute>` (5.5) |
| `dangerouslySetInnerHTML` | not used by the renderer |
| `autoFocus` | `autofocus: true` on the element (the focus *engine* is separate: section 13) |

Text: `{label}` -> `"{label}"` or `{label}`; `{count} games` -> `"{count} games"`; a `String` expression that
contains quotes or method calls goes in braces: `{t.t("library.title")}`. Numbers print with `{}` formatting:
write the same rounding as the TS (`{value:.1}` for `toFixed(1)`).

Attribute values are strings, numbers, `bool`, or an `Option` of those; `String` and `&str` both work.

### 5.2 Conditionals

```tsx
{open && <Menu />}
{error ? <p className="err">{error}</p> : <List items={items} />}
{items.length > 0 && (<ul>...</ul>)}
```

```rust
if open() { Menu {} }
if let Some(error) = error { p { class: "err", "{error}" } } else { List { items } }
if !items.is_empty() { ul { ... } }
```

`match` works the same way inside rsx: `{match tab { Tab::A => rsx! { A {} }, Tab::B => rsx! { B {} } }}`.
A variable holding JSX (`const badge = x ? <b/> : null`) -> `let badge = x.then(|| rsx! { b {} });` and `{badge}`.

### 5.3 Lists and keys

```tsx
{games.map((game) => <GameCard key={game.id} game={game} />)}
```

```rust
for game in games.iter() {
    GameCard { key: "{game.id}", game: game.clone() }
}
```

- `key` is always a formatted string and must be the same key the TS used. Keep keys: the focus engine and the
  per-component state depend on components keeping their identity when the list reorders.
- `.map((x, i) => ...)` -> `for (i, x) in list.iter().enumerate() { ... }`.
- A list built imperatively (`const children: ReactNode[] = []; children.push(<X/>)`) ->
  `let mut children: Vec<Element> = Vec::new(); children.push(rsx! { X { key: "..." } });` then
  `{children.into_iter()}`.
- `key` on a component to force a remount (`<CoverMenu key={menu.focusKey} />`): the same, `key: "{...}"`.

### 5.4 Inline styles

```tsx
style={{ width: `${w}px`, transform: `translateX(${x}px)`, '--progress': p } as CSSProperties}
```

```rust
width: "{w}px", transform: "translateX({x}px)", style: "--progress: {p};",
```

Standard properties are attributes in snake_case (`background_image`, `grid_template_columns`, `z_index`). Custom
properties (`--x`) and anything unusual go in one `style: "..."` string. Do not use both `style:` and property
attributes for the same property. A style object built conditionally -> build one `String` and pass `style: "{s}"`.
Numbers: React appended `px` to bare numbers for length properties; write the `px` yourself.
A declaration the next string no longer has is removed, as in React (`dom_bridge.js` does that: Dioxus itself keeps it).

### 5.5 Spreading attributes and handlers

```tsx
<button ref={ref} className="btn" {...props}>
```

```rust
button { "data-ref": "{control.node}", class: "btn", ..control.props }
```

`props` is a `Vec<Attribute>`. Build one with `Attribute::new("data-focused", "true", None, false)` for an
attribute and the handler-named functions of the prelude for a listener: `onclick(move |evt: MouseEvent| ..)`,
`onpointerenter(handler)`. The spread goes after the element's own attributes and before its children.
A component that accepts arbitrary element attributes declares
`#[props(extends = GlobalAttributes)] attributes: Vec<Attribute>` and spreads `..attributes`.

### 5.6 SVG

Element names as in SVG (`svg`, `path`, `circle`, `g`, `clipPath`, `linearGradient`); attributes in snake_case
(`view_box: "0 0 24 24"`, `stroke_width: "1.4"`, `stroke_linecap: "round"`, `fill: "none"`,
`clip_path: "url(#{id})"`), or quoted (`"stroke-width": "1.4"`) when in doubt. `xmlns` is not needed.

## 6. Events on elements

Use Dioxus handlers for events on elements the component renders. They are synchronous: `evt.prevent_default()`
and `evt.stop_propagation()` work, and bubbling follows the Dioxus tree (as React's followed the React tree).

| React | Dioxus | data |
| --- | --- | --- |
| `onClick`, `onDoubleClick`, `onContextMenu`, `onMouseDown/Up/Move/Enter/Leave` | `onclick`, `ondoubleclick`, `oncontextmenu`, `onmousedown`... | `evt.client_coordinates().x`, `.page_coordinates()`, `.screen_coordinates()`, `.element_coordinates()`, `evt.trigger_button()` (`Option<MouseButton>`), `evt.held_buttons()`, `evt.modifiers()` |
| `onPointerDown/Up/Move/Enter/Leave/Cancel` | `onpointerdown`... | the mouse data plus `evt.pointer_type()` (`"mouse"`, `"touch"`, `"pen"`), `evt.pointer_id()`, `evt.is_primary()` |
| `onKeyDown`, `onKeyUp` | `onkeydown`, `onkeyup` | `evt.key()` (`Key::Enter`, `Key::Character(s)`; `evt.key().to_string()` is `event.key`), `evt.code()`, `evt.modifiers().ctrl()/shift()/alt()/meta()`, `evt.is_auto_repeating()` (`event.repeat`), `evt.is_composing()` |
| `onWheel` | `onwheel` | `evt.delta()` (`WheelDelta::Pixels(v)`, `.strip_units().y`) |
| `onScroll` | `onscroll` | `evt.scroll_top()`, `.scroll_left()`, `.scroll_height()`, `.client_height()`... |
| `onChange` (input, textarea, select) | **`oninput`** | `evt.value()` (`String`), `evt.checked()` |
| `onInput` | `oninput` | same |
| `onFocus`, `onBlur` on the field itself | `onfocus`, `onblur` | |
| `onFocus`, `onBlur` on a container (React's bubble) | **`onfocusin`, `onfocusout`** | |
| `onAnimationEnd`, `onTransitionEnd` | `onanimationend`, `ontransitionend` | `evt.animation_name()` |
| `onLoad`, `onError` (img, audio) | `onload`, `onerror` | |
| `onSubmit` | `onsubmit` (+ `evt.prevent_default()`) | |

Rules:

- **React's `onChange` on a form field is the DOM `input` event: always `oninput`.** (A component prop named
  `onChange` is just a prop: `on_change`.)
- Controlled input: `input { value: "{text}", oninput: move |evt| text.set(evt.value()) }`. Checkbox:
  `input { r#type: "checkbox", checked: on(), oninput: move |evt| on.set(evt.checked()) }`.
- There is **no `event.target` / `event.currentTarget`** in a Dioxus handler.
  - `if (event.target !== event.currentTarget) return` (ignore events from children): the children that must not
    trigger it call `evt.stop_propagation()`; or, when that would change other behaviour, register
    `dom::listen(node, "click", ListenOptions::SELF_ONLY, ..)` in an effect instead of the rsx handler. For
    `onAnimationEnd`, compare `evt.animation_name()` with the element's own animation name instead.
  - `event.currentTarget.getBoundingClientRect()`: `node.rect().await` on the element's `NodeRef`.
  - `event.target.value`: `evt.value()`. `event.currentTarget.blur()`: `node.blur()`.
  - "Was the target a text field / inside X?": a `dom::listen` / `dom::listen_sync` listener gets
    `event.target` (`DomTarget`: `tag`, `editable`, `class_name`, `in_dialog`, `focus_key`, `node()`).
- Fields Dioxus does not expose (`movementX`, `event.detail`, `timeStamp`): use `dom::listen` on the node.
- An `async` handler is allowed (`onclick: move |_| async move { ... }`); it is a task tied to the component
  (cancelled if it unmounts). Do not hold borrows across its awaits.
- `window` / `document` listeners, capture-phase listeners, and listeners on elements you did not render are
  never rsx handlers: section 9.3. Note that keys pressed while nothing in the page has DOM focus go to `body`
  and only reach `window` listeners.

## 7. State outside components

### 7.1 zustand stores

```ts
interface UiState {
  screen: Screen
  toasts: Toast[]
  setScreen: (screen: Screen) => void
  pushToast: (toast: Toast) => void
}
export const useUiStore = create<UiState>()((set, get) => ({
  screen: 'library',
  toasts: [],
  setScreen: (screen) => set({ screen }),
  pushToast: (toast) => set((s) => ({ toasts: [...s.toasts, toast] }))
}))
```

```rust
#[derive(Clone, Debug)]
pub struct UiState {                       // the data fields only, same names, snake_case
    pub screen: Screen,
    pub toasts: Shared<Vec<Toast>>,        // collections: Shared<..> (cheap clone, identity comparison)
}

pub static UI_STORE: StoreApi<UiState> = create(|| UiState {
    screen: Screen::Library,
    toasts: Shared::default(),
});

impl StoreApi<UiState> {                   // the actions: inherent methods on the store
    pub fn set_screen(&'static self, screen: Screen) {
        self.set_state(|s| s.screen = screen);
    }
    pub fn push_toast(&'static self, toast: Toast) {
        self.set_state(|s| s.toasts = s.toasts.updated(|list| list.push(toast)));
    }
}

/// `useUiStore(selector)`.
pub fn use_ui_store<S: PartialEq + 'static>(selector: impl Fn(&UiState) -> S + 'static) -> S {
    UI_STORE.use_select(selector)
}
```

| TS | Rust |
| --- | --- |
| `useUiStore((s) => s.screen)` | `use_ui_store(\|s\| s.screen)` |
| `useUiStore((s) => s.setScreen)` (selecting an action) | nothing: call `UI_STORE.set_screen(..)` |
| `useUiStore()` (whole state) | `UI_STORE.use_state()` (`Rc<UiState>`; re-renders on every change) |
| `useUiStore.getState().screen` | `UI_STORE.get_state().screen` (an `Rc` snapshot; or `UI_STORE.with(\|s\| s.screen)`) |
| `useUiStore.getState().pushToast(t)` | `UI_STORE.push_toast(t)` |
| `useUiStore.setState({ screen })` | `UI_STORE.set_state(\|s\| s.screen = screen)` |
| `useUiStore.setState((s) => ({ n: s.n + 1 }))` | `UI_STORE.set_state(\|s\| s.n += 1)` |
| `useUiStore.subscribe((state, prev) => ..)` | `UI_STORE.subscribe(\|state, prev\| ..)` -> `Unsubscribe` |
| `useUiStore.getInitialState()` / test reset | `UI_STORE.get_initial_state()` / `UI_STORE.reset()` |
| `get()` inside an action | `self.get_state()` |
| `set(partial)` inside an action | `self.set_state(\|s\| ..)` |

- Naming: `useXStore` -> `static X_STORE` + `pub fn use_x_store(selector)`.
- The selector's result must be `PartialEq`; the component re-renders when it changes. Selecting a collection:
  it is a `Shared<Vec<..>>`, compared by identity like the JS array was, so every action that changes it must
  assign a new one (`s.list = s.list.updated(|l| ..)` or `Shared::new(vec)`), exactly as the TS made a new array.
  Derived selections (`s.toasts.length`) are plain values.
- `set_state` always notifies (zustand notified whenever the object changed); use `set_state_if(|s| -> bool)`
  where the TS returned the same state object to skip the update.
- `get_state()` is a snapshot: do not keep it across an `.await` and expect it to be current; call it again.
- Async actions: `pub fn refresh(&'static self) { rt::spawn_detached(async move { ... self.set_state(..) }) }`
  when the TS did not await the action anywhere; `pub async fn refresh(&'static self)` when callers awaited it.
- Stores are per window (each window has its own, as each Electron window did) and only usable on the UI thread.

### 7.2 Module-level variables

```ts
let frozen = false
const layers: Layer[] = []
const handlers = new Map<string, Handler>()
```

```rust
static FROZEN: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
static LAYERS: WindowLocal<RefCell<Vec<Layer>>> = WindowLocal::new(|| RefCell::new(Vec::new()));
static HANDLERS: WindowLocal<RefCell<HashMap<String, Handler>>> = WindowLocal::new(|| RefCell::new(HashMap::new()));

FROZEN.set(true);  let frozen = FROZEN.get();
LAYERS.with_mut(|layers| layers.push(layer));
let top = LAYERS.with_ref(|layers| layers.last().cloned());
```

`WindowLocal<RefCell<T>>`: `with_ref`, `with_mut`, `set`, `replace`, `cloned`, `take`. `WindowLocal<Cell<T>>`:
`get`, `set`, `replace`. **Never call back into other code from inside `with_mut` / `with_ref`** (a handler that
touches the same value panics with "already borrowed"): copy what you need out, then call. A map of callbacks
stores `Rc<dyn Fn(..)>` so it can be cloned out before it is called.

True constants (lookup tables, regexes) stay ordinary `const` / `static` / `LazyLock`.

### 7.3 Functions stored as values

Callbacks kept in module state or passed between non-component code: `Rc<dyn Fn(Args) -> R>`; "returns a function
that undoes it" -> `Unsubscribe` (`Box<dyn FnOnce()>`): `let off = subscribe(..); ... off();`.
`react::unsubscribe_all(vec![a, b])` joins several; `react::noop_unsubscribe()` is the empty one.

### 7.4 Module side effects: `init()`

A TS module that does something when imported (`api.on(...)` at module level, `navigator.getBattery()`, a
subscription between stores, `import './i18n/followSettings'`) gets:

```rust
/// What importing this module did in the renderer. Called once per window by `entry`.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) { return; }
    api_ctx::on(PlayOutEventName::LibraryChanged, |event| { ... });   // the Unsubscribe is dropped: lives as long as the window
}
```

List every such `init()` in the module's doc comment; `entry` (the port of main.tsx) and `app` call them in the
original import order. Stores themselves need no `init()` (they are created on first use).

## 8. Async work and loading state

```tsx
const [data, setData] = useState<Details | null>(null)
const [loading, setLoading] = useState(true)
useEffect(() => {
  let live = true
  setLoading(true)
  api.getDetails(id).then((d) => { if (live) { setData(d); setLoading(false) } })
     .catch((err) => { if (live) { setError(String(err)); setLoading(false) } })
  return () => { live = false }
}, [id])
```

```rust
let mut data = use_signal(|| None::<Details>);
let mut loading = use_signal(|| true);
let mut error = use_signal(|| None::<String>);
use_effect_with(id.clone(), move |id| {
    let id = id.clone();
    loading.set(true);
    let task = spawn(async move {                       // tied to the component
        match api().get_details(id).await {
            Ok(details) => { data.set(Some(details)); loading.set(false); }
            Err(err) => { error.set(Some(err.to_string())); loading.set(false); }
        }
    });
    move || task.cancel()                               // the `live = false` of the original
});
```

- **`spawn(..)`** (Dioxus): the task belongs to the component and is dropped when it unmounts. Use it for work
  whose only purpose is to update this component (everything that had a `live` / `cancelled` / `mounted` flag).
  Cancel it in the cleanup when the effect re-runs.
- **`rt::spawn_detached(..)`**: a promise nobody awaited (`void api.launch(id)`, `.catch(log)`); it finishes even
  if the component is gone. Never write a component's signal from it (the signal may be dropped: that panics);
  write stores.
- `await` inside an event handler: `onclick: move |_| async move { ... }` or `spawn(async move { ... })`.
- `Promise.all([a, b])` -> `futures::join!(a, b)` / `futures::future::join_all(list).await`.
  `Promise.race` -> `futures::select!` / `tokio::select!`.
- API errors are `ApiError`: `.catch((err) => log.warn('x', err))` -> `if let Err(err) = .. { log.warn(..) }`.
  An un-awaited call whose rejection was ignored still must not be awaited inline in a sync function: detach it.
- The API takes owned arguments and returns `ApiResult<T>`; method names are the camelCase ones in snake_case.
- Do not use `use_resource` / `use_future`.

## 9. The DOM (`crate::dom`)

### 9.1 Addressing elements

| TS | Rust |
| --- | --- |
| `ref.current` | the `NodeRef` (`use_node_ref()` + `"data-ref": "{node}"`) |
| `window`, `document`, `document.documentElement`, `document.body` | `NodeRef::window()`, `::document()`, `::html()`, `::body()` |
| `document.activeElement` | `NodeRef::active_element()` |
| `document.querySelector(sel)` | `NodeRef::query_document(sel)` |
| `el.querySelector(sel)`, `el.closest(sel)`, `el.parentElement` | `node.query(sel)`, `node.closest(sel)`, `node.parent()` (at most three steps) |
| `` `[data-id="${CSS.escape(id)}"]` `` | `format!("[data-id=\"{}\"]", dom::css_escape(&id))` |

A `NodeRef` is resolved in the page every time it is used: it is never stale.

### 9.2 Reads and writes

Writes (return at once, applied in order, shortly after the current handler returns):

`focus()`, `focus_prevent_scroll()`, `blur()`, `click()`, `scroll_into_view(ScrollIntoViewOptions)`,
`scroll_to(left, top, behavior)`, `scroll_by(..)`, `set_scroll_left(x)`, `set_scroll_top(y)`, `add_scroll(dx, dy)`,
`add_class(name)`, `remove_class(name)`, `toggle_class(name, on)`, `set_attr(name, value)`, `remove_attr(name)`,
`set_data(name, Option<&str>)` (`el.dataset[name]`, camelCase name), `set_style(name, value)`,
`remove_style(name)`, `set_value(v)`, `select()`, `set_pointer_capture(id)`, `release_pointer_capture(id)`.

Reads (`async`, `None`/`false`/`0` when the element is not in the page):

`rect()` -> `Option<DomRect>`; `metrics()` -> `Option<ElementMetrics>` (rect, `client_*`, `offset_*`, `scroll_*`,
margins, paddings, gaps, `class_name`, `tag`, `data`, `node_ref`, `focus_key`: everything layout code reads, in one
round trip); `children_metrics()`, `query_all_metrics(sel)`, `count(sel)`, `computed_style(prop)`,
`computed_styles(&[..])`, `exists()`, `is_connected()`, `is_active_element()`, `contains_active_element()`,
`contains(other)`, `matches(sel)`, `has_class(name)`, `attr(name)`, `value()`, `text()`,
`has_pointer_capture(id)`.

```tsx
const rect = ref.current?.getBoundingClientRect()
if (!rect) return
setPos({ x: rect.left, y: rect.bottom })
```

```rust
spawn(async move {
    let Some(rect) = node.rect().await else { return };
    set_if_changed(&mut pos, Pos { x: rect.left, y: rect.bottom });
});
```

- A read needs a task: in an effect or handler, wrap the measuring part in `spawn(async move { .. })` (component
  work) and cancel it in the cleanup if the effect can re-run.
- A sync function that returned a measurement (`function gridColumns(el): number`) becomes `async fn`, and its
  callers await it. Do not cache measurements to keep a function sync unless the TS cached them.
- Several operations that must not be separated by a paint (toggle a class, measure, toggle back) or that belong
  together: one `dom::Batch`:

  ```rust
  let mut batch = Batch::new();
  batch.push(row, ops::add_class(&["is-measuring"]));
  let natural = batch.push(row, ops::children_metrics());
  batch.push(row, ops::remove_class(&["is-measuring"]));
  let Some(done) = batch.run().await else { return };
  let widths = done.get(natural).unwrap_or_default();
  ```
- Imperative class / attribute / style writes are for what the TS wrote imperatively (`el.classList.add`,
  `document.documentElement.dataset.inputMethod = ..`, `el.style.setProperty`). What the TSX rendered
  declaratively stays declarative in rsx. Do not write imperatively to an attribute that rsx also sets on that
  element (the next render overwrites it, as in React).
- `ElementMetrics::data` also contains Dioxus' own `dioxusId` and our `ref` entries: look up the keys you need,
  do not compare whole maps.
- `window.innerWidth`, `devicePixelRatio`, `document.hasFocus()`, `visibilityState` -> `dom::window_info().await`.
  `window.matchMedia(q).matches` -> `dom::match_media(q).await`. `document.fonts.ready` -> `dom::fonts_ready().await`.

### 9.3 Listeners, observers, frames

```tsx
useEffect(() => {
  const onKey = (e: KeyboardEvent) => { if (e.key === 'Escape') { e.preventDefault(); close() } }
  window.addEventListener('keydown', onKey, true)
  return () => window.removeEventListener('keydown', onKey, true)
}, [close])
```

```rust
use_mount(move || {
    dom::listen_sync(NodeRef::window(), "keydown", ListenOptions::CAPTURE, move |event| {
        if event.key == "Escape" { close(); return EventReply::PREVENT_DEFAULT; }
        EventReply::NONE
    })
});
```

| TS | Rust |
| --- | --- |
| `target.addEventListener(type, f, opts)` + `removeEventListener` | `let off = dom::listen(target, type, ListenOptions::.., f);` ... `off()` |
| a listener that calls `preventDefault()` / `stopPropagation()` | `dom::listen_sync(.., \|event\| -> EventReply)` |
| `{ capture: true }`, `{ once: true }` | `ListenOptions::CAPTURE`, `ListenOptions { once: true, ..ListenOptions::DEFAULT }` |
| `scroll`, `resize`, `pointermove`, `mousemove` listeners | `ListenOptions::FRAME` (at most one event per frame, the newest) |
| `new ResizeObserver(cb).observe(el)` / `.disconnect()` | `dom::observe_resize(node, \|entries\| ..)` / `observe_resize_all(node, selector, ..)` |
| `matchMedia(q).addEventListener('change', f)` | `dom::watch_media(q, \|matches\| ..)` |
| `requestAnimationFrame(f)` / `cancelAnimationFrame` | `dom::request_animation_frame(\|now\| ..)` (returns the cancel) or `dom::next_frame().await` |
| a `requestAnimationFrame` loop | `dom::animation_frames(\|frame\| ..)` (returns the stop) |
| `navigator.getGamepads()` polled per frame | `dom::gamepad_frames(\|frame\| ..)` (`frame.pads`, `frame.has_focus`, `frame.hidden`) |
| `pad.vibrationActuator.playEffect(..)` | `dom::rumble(index, ms, weak, strong)` |
| `navigator.getBattery()` + its events | `dom::watch_battery(\|state\| ..)` |

- The handler gets a `&DomEvent`: `key`, `code`, `repeat`, `ctrl_key`.., `button`, `buttons`, `client_x`..,
  `movement_x`.., `pointer_type`, `pointer_id`, `delta_x`.., `animation_name`, `target: DomTarget`,
  `current_is_target`, `has_focus`, `hidden`, `gamepad`.
- `listen_sync` blocks the page until the handler returns: keep it short, never use it for high-frequency events,
  and remember that DOM *reads* cannot be awaited inside it (start a task for the follow-up).
- The listener's element must be in the page when you register: register in an effect, not during render.
- Everything returns an `Unsubscribe`; return it (or call it) from the effect's cleanup.
- `ResizeObserver` on the component's own element only to learn its size: Dioxus' `onresize` handler is fine too.

### 9.4 The escape hatch: `// DOM-JS:`

A DOM algorithm that reads and writes layout in a loop, or uses an API `dom` does not wrap (the `<audio>` element's
`play()` / `currentTime`, text measurement, selection ranges), may run a script with `dom::js` / `dom::js_run`:

```rust
// DOM-JS: transliteration of fitText() in lib/fitText.ts (measure-and-shrink loop must run in one task).
const FIT_TEXT_JS: &str = r#"
const el = po.node(args.el);
if (!el) return null;
...
return size;
"#;
let size: Option<f64> = dom::js(FIT_TEXT_JS, serde_json::json!({ "el": node, "max": max })).await;
```

Rules: the script is a `const` next to its caller, marked `// DOM-JS:` with the TS function it transliterates; all
input goes through `args` (never string-format values into the script); elements are passed as `NodeRef`s and
resolved with `po.node(..)`; it returns JSON. Add it to your batch's not-ported notes (it is code that stayed
JavaScript). Prefer the typed helpers whenever they can express it.

## 10. The API and its events

```tsx
import { api } from '../api/client'
const settings = await api.getSettings()
useEffect(() => api.on('overlay:state', (s) => setOpen(s.open)), [])
```

```rust
use crate::api::client::api;
let settings = api().get_settings().await?;
use_api_event(PlayOutEventName::OverlayState, move |event| {
    if let PlayOutEvent::OverlayState(state) = event { set_if_changed(&mut open, state.open); }
});
```

- `api.on(name, listener)` outside a component (stores, `init()`, effects with dependencies):
  `let off = api_ctx::on(PlayOutEventName::X, move |event| { let PlayOutEvent::X(payload) = event else { return }; .. });`
  `api_ctx::on_events(&[..], ..)` for one listener on several events.
- Listeners run on the window's thread, inside its runtime: they may touch stores, signals and window-locals.
- `use_api()` gives the `Arc<dyn PlayOutApi>` in a component; `api()` is the same value anywhere.
- `window.playout` existence checks (`if (!window.playout)`): `api_ctx::try_api().is_none()`.
- `new URLSearchParams(window.location.search).get('x')` -> `page::search_param("x")`.

## 11. Timers and time

| TS | Rust |
| --- | --- |
| `const t = setTimeout(f, ms)` / `clearTimeout(t)` | `let t = rt::set_timeout(ms, f);` / `rt::clear_timeout(t)` (accepts `Timer` or `Option<Timer>`) |
| `setInterval(f, ms)` / `clearInterval(t)` | `rt::set_interval(ms, f)` / `rt::clear_interval(t)` |
| `setTimeout(f, 0)` | `rt::set_timeout(0, f)`: `f` runs after the commit under way (rendered, in the page, all its effects run), which is what a zero timeout in React amounted to |
| `await new Promise((r) => setTimeout(r, 0))` | `rt::zero_timeout().await` (`sleep_ms(0)` does not wait for a commit) |
| `queueMicrotask(f)`, `Promise.resolve().then(f)` | `rt::queue_microtask(f)` |
| `await new Promise((r) => setTimeout(r, ms))` | `rt::sleep_ms(ms).await` |
| `Date.now()` | `rt::date_now()` (`i64` ms) |
| `performance.now()` | `rt::performance_now()` (`f64` ms) |
| `new Date()` and date math | `chrono`, starting from `rt::date_now()` so tests can control it |

`Timer` is `Copy`. A timer keeps running after the component that started it unmounts (as in JS): every
`setTimeout` the TS cleared in a cleanup must be cleared in the Rust cleanup, and a timer the TS never cleared must
not write a component signal (write a store, or guard with a `use_ref` flag as the TS did). Timer handles in
components live in `use_ref(|| None::<Timer>)`.

## 12. Portals

```tsx
return createPortal(<div className="modal-backdrop">{children}</div>, document.body)
```

```rust
rsx! {
    Portal {
        div { class: "modal-backdrop", {children} }
    }
}
```

`crate::portal::Portal` moves its DOM subtree to a layer at the end of the root element (outside every clipping
or transformed ancestor) while the component stays where it is in the tree: contexts reach the children and
events bubble to the logical parent, as with React portals. Conditional portal
(`open ? createPortal(..) : null`): `if open { Portal { .. } }`. All portals of the renderer target
`document.body`; nothing else is supported.

## 13. Spatial navigation (`crate::spatial`, used through `crate::input::focus`)

`input/focus.rs` re-exports `spatial` exactly as input/focus.ts re-exported Norigin; screens and components import
from `crate::input::focus` (or `crate::input`) only.

### 13.1 Contract of `playout_ui::spatial` (Norigin 3.4 semantics)

`spatial` is a port of the library itself: `@noriginmedia/norigin-spatial-navigation` 3.4.0, which is
`-core` 4.2.0 (the engine) plus `-react` 3.3.0 (`useFocusable`, `FocusContext`), the versions package-lock.json pins
(MIT). Behaviour questions this section does not answer are answered by that source; `spatial/mod.rs` describes
the module, and `spatial/tests.rs` shows every behaviour below in a test.

```rust
pub const ROOT_FOCUS_KEY: &str = "SN:ROOT";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Direction { Up, Down, Left, Right }        // as_str(): "up" | "down" | "left" | "right"; FromStr

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FocusDetails { pub source: Option<String> }           // `{ source: 'mouse' }`
impl FocusDetails { pub fn source(source: impl Into<String>) -> Self }

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FocusableComponentLayout { pub left: f64, pub top: f64, pub width: f64, pub height: f64,
                                      pub x: f64, pub y: f64, pub node: Option<NodeRef> }

#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeyPressDetails { pub pressed_keys: HashMap<String, u32> }

#[derive(Clone, Debug, Default, PartialEq)]
pub struct InitConfig { pub debug: bool, pub visual_debug: bool, pub native_mode: bool, pub throttle: u32,
                        pub throttle_keypresses: bool, pub use_get_bounding_client_rect: bool,
                        pub should_focus_dom_node: bool, pub should_use_native_events: bool, pub rtl: bool }
// InitConfig::default() is Norigin's defaults: everything off, throttle 0.
#[derive(Clone, Debug, PartialEq, Eq)]                            // KeyMap::default(): arrows and Enter
pub struct KeyMap { pub left: Vec<String>, pub right: Vec<String>, pub up: Vec<String>, pub down: Vec<String>,
                    pub enter: Vec<String> }

pub fn init(config: InitConfig);
pub fn destroy();
pub fn set_key_map(key_map: KeyMap);
pub fn set_focus(focus_key: &str);                                // `void setFocus(key)`
pub fn set_focus_with(focus_key: &str, details: FocusDetails);    // `void setFocus(key, details)`
pub fn get_current_focus_key() -> Option<String>;
pub fn navigate_by_direction(direction: Direction, details: FocusDetails);
pub fn pause();
pub fn resume();
pub fn update_all_layouts();
pub fn does_focusable_exist(focus_key: &str) -> bool;
pub fn clear_last_focused_child(focus_key: &str);
pub fn idle() -> impl Future<Output = ()> + 'static;              // every requested focus change is made and reported

pub struct SpatialNavigation;
impl SpatialNavigation {
    pub fn on_enter_press(details: KeyPressDetails);
    pub fn on_enter_release();
    /// The focused element's `on_arrow_press`; `false` when it consumed the press (navigation must not run).
    pub fn on_arrow_press(direction: Direction, details: KeyPressDetails) -> bool;
    pub fn on_arrow_release(direction: Direction);
    pub fn is_descendant_of(focus_key: &str, parent_focus_key: &str) -> bool;
}

pub type EnterPressHandler = Rc<dyn Fn(KeyPressDetails)>;
pub type EnterReleaseHandler = Rc<dyn Fn()>;
pub type ArrowPressHandler = Rc<dyn Fn(Direction, KeyPressDetails) -> bool>;   // false = consume
pub type ArrowReleaseHandler = Rc<dyn Fn(Direction)>;
pub type FocusHandler = Rc<dyn Fn(FocusableComponentLayout, FocusDetails)>;    // onFocus and onBlur

#[derive(Clone, Default)]
pub struct UseFocusableConfig {
    pub focus_key: Option<String>,                 // None: generated ("sn:focusable-item-N")
    pub focusable: Option<bool>,                   // default true
    pub save_last_focused_child: Option<bool>,     // default true
    pub track_children: Option<bool>,              // default false
    pub auto_restore_focus: Option<bool>,          // default true
    pub force_focus: Option<bool>,                 // default false
    pub is_focus_boundary: Option<bool>,           // default false
    pub focus_boundary_directions: Option<Vec<Direction>>,
    pub preferred_child_focus_key: Option<String>,
    pub on_enter_press: Option<EnterPressHandler>,
    pub on_enter_release: Option<EnterReleaseHandler>,
    pub on_arrow_press: Option<ArrowPressHandler>,
    pub on_arrow_release: Option<ArrowReleaseHandler>,
    pub on_focus: Option<FocusHandler>,
    pub on_blur: Option<FocusHandler>,
}

#[derive(Clone, PartialEq)]
pub struct UseFocusableResult {
    pub node: NodeRef,                             // TS `ref`: put `"data-ref": "{node}"` on the element
    pub focused: bool,
    pub has_focused_child: bool,                   // only tracked with track_children
    pub focus_key: String,
    pub focus_self: Callback<FocusDetails>,        // `focusSelf(details?)`: focus_self.call(FocusDetails::default())
}
pub fn use_focusable(config: UseFocusableConfig) -> UseFocusableResult;

#[component] pub fn FocusContext(value: String, children: Element) -> Element;   // <FocusContext.Provider value={focusKey}>
pub fn use_focus_context() -> String;              // useContext(FocusContext); ROOT_FOCUS_KEY outside any provider
```

Also there, for what the renderer does not use: `init_with(config, InitExtras)` (a `LayoutAdapter`, the distance
method, `on_utter_text`, `focus_on_preset_key`), `use_focusable_with(config, UseFocusableExtras)`
(`next_focus_resolver`, `measure_children_layout`, `accessibility_label`), `set_throttle`, `update_rtl`, and
`SpatialNavigation::{service, add_focusable, remove_focusable, update_focusable, get_key_map}`.

Behaviour the engine guarantees (what the renderer relies on):

- A focusable's parent is the nearest `FocusContext` above the component that called `use_focusable`
  (`ROOT_FOCUS_KEY` when none), as it was on the component's first render. Components register in a mount effect
  and unregister on unmount; a changed config (`focusable`, `preferred_child_focus_key`, boundary flags, handlers)
  reaches the engine in an effect after the render that passed it. Handlers are those of the latest render. They
  are compared by `Rc` identity, as React compared closures: a new `Rc::new(..)` on every render is fine and costs
  one cheap engine update per render, exactly what an inline arrow function cost in the original.
  `focus_key`, `save_last_focused_child`, `track_children`, `auto_restore_focus` and `force_focus` are read once,
  at registration, as in the original.
- `set_focus(key)`: a leaf gets the focus. A container hands it on, level by level: to its remembered last focused
  child (`save_last_focused_child`, on by default) if that child still exists and is focusable; else to its
  `preferred_child_focus_key` if that component exists, is focusable and is a descendant; else to its focusable
  child nearest the top left. **The remembered child wins over the preferred one**; `clear_last_focused_child(key)`
  makes a container start from its preferred child again. The previous element gets `on_blur`, the new one
  `on_focus` (focusing the focused element again calls `on_focus` again); `focused` / `has_focused_child` change
  and the affected components re-render; with a new focused leaf every registered ancestor that is entered or
  left gets `on_focus` / `on_blur` too.
- `set_focus` with a key nothing is registered under is not a no-op: the current element is blurred and the key
  is remembered, so `get_current_focus_key()` answers it, and the component is focused when it registers under
  that key later ("preset key").
- `set_focus(ROOT_FOCUS_KEY)` / `set_focus("")` focuses the `force_focus` component nearest the top left, and does
  nothing when there is none. So does `navigate_by_direction` when nothing (or a component that is gone) has the
  focus.
- `navigate_by_direction`: from the focused element, the nearest focusable sibling in that direction (Norigin's
  distance rules: a sibling overlapping the element across the axis of travel counts five times nearer than a
  diagonal one); none among the siblings: the search continues from the parent among its siblings, and stops at a
  container with `is_focus_boundary` (for that direction, with `focus_boundary_directions`). A container that is
  reached this way hands the focus on as `set_focus` does (its last focused child first).
- Equal candidates (in both of the above) resolve to the first in the document, also when it was inserted later than
  the others (the original: the one registered first, which was the first in the document among those that mounted
  together). An element counts after the focusables it holds. The engine asks the page for this order
  (`LayoutAdapter::document_order`) when components register and with each measurement; keys that look like array
  indices (`"0"`, `"12"`) still come first, by number, as in the original. Do not count on render order for it:
  Dioxus renders the roots of a fragment and the items of a `for` first to last, but the components inside one element
  (`div { A {} B {} }`) **last to first**. Only where there is no page (a headless test with the default adapter) does
  the render order decide.
- `set_focus` and `navigate_by_direction` are fire-and-forget, as the promises of the original were never
  awaited: **do not read `get_current_focus_key()` on the next line and expect the new key**; react to the change
  through `focused` / `has_focused_child` / `on_focus`. A change takes longer than it did: positions are measured
  in the page, and the answer arrives a few milliseconds later, not within microtasks. Where the TypeScript
  looked at the outcome "one tick later" (`setTimeout(() => { if (getCurrentFocusKey() === before) .. }, 0)`),
  await `spatial::idle()` instead of using a zero timeout:

  ```rust
  let before = get_current_focus_key();
  navigate_by_direction(Direction::Down, FocusDetails::default());
  spawn(async move {
      crate::spatial::idle().await;
      if get_current_focus_key() == before { /* nowhere to go */ }
  });
  ```
- A screen may call `set_focus(its container)` in its own mount effect although its children register after it
  (Dioxus runs a parent's effects first): requests made while rendered components have not registered yet wait
  for them.
- `get_current_focus_key()`, `does_focusable_exist()`, `is_descendant_of()` answer synchronously from the
  engine's registry. `is_descendant_of(key, ancestor)` is false for `key == ancestor`.
- When the focused component (or a container holding it) unmounts and its parent has `auto_restore_focus`,
  focus moves to that parent container 300 ms later, once for all the components that unmounted meanwhile, and
  not at all if `set_focus` was called in between. Until then `get_current_focus_key()` still answers the key
  of the component that is gone: check `does_focusable_exist(..)`, as the TypeScript did.
- `pause()` stops `navigate_by_direction` (and the engine's own key listener) until `resume()`. It does **not**
  stop `set_focus`, nor `SpatialNavigation::on_enter_press` / `on_arrow_press` / the release functions: gate those
  where the TypeScript gated them.
- `SpatialNavigation::on_enter_press` / `on_enter_release` / `on_arrow_release` do nothing when the focused
  component is gone or not `focusable`; `on_arrow_press` still asks a component that is no longer focusable (it
  may be left), and answers `true` when nothing is focused.
- The engine never moves DOM focus (`should_focus_dom_node: false`). Like the original it has window key
  listeners of its own, which `input/focus.rs` leaves without keys (`set_key_map` with unbound entries), so
  `input/actions.rs` drives it. It writes one attribute: the element that receives the focus gets
  `data-focused="true"` (and, as in the original, the engine does not take it off again: an element whose
  `data-focused` matters renders the attribute itself from `focused`, as `use_focusable_control` does).
- `layout` in `on_focus` / `on_blur` is the layout measured for that call: page coordinates from the
  `offsetLeft` / `offsetTop` chain (CSS transforms do not move them), `node` the component's `NodeRef`.

### 13.2 Using it

```tsx
const { ref, focusKey, hasFocusedChild } = useFocusable<object, HTMLDivElement>({
  focusKey: rowFocusKey(id), trackChildren: true, saveLastFocusedChild: true
})
return (
  <FocusContext.Provider value={focusKey}>
    <div ref={ref} className="row">{children}</div>
  </FocusContext.Provider>
)
```

```rust
let focusable = use_focusable(UseFocusableConfig {
    focus_key: Some(row_focus_key(&id)),
    track_children: Some(true),
    save_last_focused_child: Some(true),
    ..Default::default()
});
rsx! {
    FocusContext { value: focusable.focus_key.clone(),
        div { "data-ref": "{focusable.node}", class: "row", {children} }
    }
}
```

- Handlers: `on_enter_press: Some(Rc::new(move |_details| on_press.call(())))`. They take one argument less
  than the originals: there is no `extraProps` (a closure captures what it needs).
- `onArrowPress: (direction) => { if (direction === 'left') { goBack(); return false } return true }` ->

  ```rust
  on_arrow_press: Some(Rc::new(move |direction, _details| {
      if direction == Direction::Left {
          go_back.call(());
          return false; // consumed: the engine does not navigate
      }
      true
  })),
  ```
- A modal: `is_focus_boundary: Some(true)` on its container keeps the arrows inside;
  `focus_boundary_directions: Some(vec![Direction::Up, Direction::Down])` only for those directions. A container
  that should start at a given child: `preferred_child_focus_key: Some(key)`, and
  `clear_last_focused_child(&container_key)` before `set_focus(&container_key)` when it must not go back to the
  child it remembers.
- A screen that takes the focus when it appears:

  ```rust
  let screen = use_focusable(UseFocusableConfig {
      focus_key: Some(SCREEN_KEY.to_string()),
      preferred_child_focus_key: Some(first_key.clone()),
      ..Default::default()
  });
  use_mount(|| set_focus(SCREEN_KEY));   // the children register after this effect; the request waits for them
  ```
- `onFocus: (layout) => ref.current?.scrollIntoView(..)` -> `on_focus: Some(Rc::new(move |layout, _details| ..))`;
  `layout.node` is the component's `NodeRef` (`Option`), `layout.left` / `top` / `width` / `height` its measured
  box, `layout.x` / `y` its position inside its parent element.
- `void setFocus(key)` -> `set_focus(&key)`; `focusSelf({ source: 'mouse' })` ->
  `focus_self.call(FocusDetails::source("mouse"))`.
- `hooks/use_focusable_control.rs` (the port of useFocusableControl) returns

  ```rust
  pub struct FocusableControl {
      pub node: NodeRef, pub focused: bool, pub has_focused_child: bool, pub focus_key: String,
      pub focus_self: Callback<FocusDetails>,
      pub props: Vec<Attribute>,       // onpointerenter, onpointermove, onpointerleave, onclick, data-focused, tabindex
  }
  ```

  and is used as `button { "data-ref": "{control.node}", class: "..", ..control.props, .. }` wherever the TSX had
  `<button ref={ref} {...props}>`. Its options struct mirrors `FocusableControlOptions` field for field
  (`on_press: Option<EventHandler<()>>`, `on_focus`, `on_blur`, `on_arrow_press` as `Rc<dyn Fn>` like the engine's).

## 14. Icons (`crate::icons`)

```tsx
import { ChevronDown, X, type LucideIcon } from 'lucide-react'
<X className="modal__close-icon" />   <Check strokeWidth={3} />   <Icon size={18} />
```

```rust
use crate::icons::{ChevronDown, X, LucideIcon};
rsx! { X { class: "modal__close-icon" }  Check { stroke_width: 3.0 }  Icon { size: 18.0 } }
```

Contract of `playout_ui::icons`:

```rust
#[derive(Props, Clone, PartialEq)]
pub struct IconProps {
    #[props(default = 24.0)] pub size: f64,                       // width and height
    #[props(default = "currentColor".to_string(), into)] pub color: String,
    #[props(default = 2.0)] pub stroke_width: f64,
    #[props(default)] pub absolute_stroke_width: bool,
    #[props(default, into)] pub class: Option<String>,            // appended to "lucide lucide-<kebab-name>"
    #[props(extends = GlobalAttributes)] pub attributes: Vec<Attribute>,
}
pub type LucideIcon = fn(IconProps) -> Element;
#[allow(non_snake_case)] pub fn ChevronDown(props: IconProps) -> Element;     // one per icon the renderer imports
```

- Every icon renders what lucide-react renders:
  `<svg xmlns="http://www.w3.org/2000/svg" width height viewBox="0 0 24 24" fill="none" stroke={color}
  stroke-width stroke-linecap="round" stroke-linejoin="round" class="lucide lucide-chevron-down {class}"
  aria-hidden="true">` with the icon's paths.
- Names are lucide's PascalCase names, unchanged (`Gamepad2`, `RefreshCw`, `Trash2`).
- An icon as a value (`icon: LucideIcon`, a table `Record<string, LucideIcon>`): the type `LucideIcon`; render it
  with `let Icon = entry.icon; rsx! { Icon { class: "x" } }`. A hand-drawn icon cast to `LucideIcon` in the TS
  (GenreIcon's `Roguelike`) is a `fn(IconProps) -> Element` with the same signature.
- simple-icons: `import { siSteam } from 'simple-icons'` -> `crate::icons::simple::SI_STEAM`, a
  `SimpleIcon { title, slug, hex, path }` (`&'static str` fields); draw it as the TSX did
  (`svg { view_box: "0 0 24 24", path { d: SI_STEAM.path } }`).

## 15. CSS, images, media URLs

- **CSS**: `import './x.css'` lines are dropped. All stylesheets are embedded in the original load order
  (`styles::STYLESHEETS`) and are part of the page from the first paint. The rem scale
  (`html { font-size: calc(100vh / 108) }`) is pure CSS and needs no code. The page's root element is `#root`, as
  in the original. Never edit the copied CSS to make a port work; fix the DOM.
- **Bundled images** (`import.meta.glob('../assets/console-icons/*.png', { eager: true, query: '?url' })`):
  `assets::glob("console-icons", "png")` -> `Vec<AssetFile { path, name, stem, url }>`; one file:
  `assets::asset_url("system-logos/psx.png")` -> `Option<String>`. Imported JSON
  (`import x from './console-icons.json'`): `include_str!("../../assets/lib/console-icons.json")` + `serde_json`,
  parsed once (`LazyLock`).
- **URLs from the API** (`game.media.cover`, `media://...`, `playout-music://...`, remote art): wrap in
  `assets::media_url(&url)` wherever they go into `src`, `href`, `poster`; `assets::css_url(&url)` for
  `` `url("${x}")` `` in a style. Both leave https / data / relative URLs untouched, so wrapping is always safe.
  Optional: `assets::media_url_opt(url.as_deref())`.

  ```rust
  if let Some(cover) = cover_url(&game) { img { class: "card__cover", src: media_url(&cover), alt: "" } }
  ```

## 16. i18n

`crate::i18n` (the port of i18n/index.ts) exposes:

```rust
/// What `useT()` returned. Cheap to clone; equal when the language is the same.
#[derive(Clone)] pub struct T { .. }
impl T {
    pub fn t(&self, key: &str) -> String;                              // t('key')
    pub fn tv(&self, key: &str, vars: TranslateVars) -> String;        // t('key', { name, count })
}
impl PartialEq for T
pub fn use_t() -> T;                // re-renders the component when the language changes
pub fn t(key: &str) -> String;      // module-level t(): the current language, outside components
pub fn tv(key: &str, vars: TranslateVars) -> String;
pub fn use_language() -> String;  pub fn current_language() -> String;  pub fn set_language(code: &str);
```

```tsx
const t = useT()
<h2>{t('library.title')}</h2>
toast(t('app.sessionStarted', { title: titleOf(gameId) }))
```

```rust
use playout_shared::translate_vars;
let t = use_t();
rsx! { h2 { {t.t("library.title")} } }
toast(t.tv("app.sessionStarted", translate_vars! { "title" => title_of(&game_id) }));
```

Keys are the original strings. A `Translate` / `T` passed to a helper (`tabLabel(t, tab)`) is `&T`. A `T` moved
into a closure: clone it first (`let t2 = t.clone();`). `Intl.*` / `toLocale*String`: use the formatting helpers
that `lib/` ports provide (they own the locale rules); do not format ad hoc in components.

## 17. Pitfalls

1. **Borrow across await.** `let list = items.read(); api().x().await; use(list)` panics or deadlocks the
   signal. Clone out first: `let list = items(); ...await`. Same for `signal.write()`, `RefCell`, `CopyValue`.
2. **Read and write the same signal in one expression.** `items.write().push(items.read().len())` panics. Bind the
   read first.
3. **Writing a signal during render** re-renders forever (and Dioxus warns). Derive values with plain `let`, or
   write in an effect / handler. The same applies to store `set_state` during render.
4. **`.set()` to an equal value still re-renders.** In effects, listeners and subscriptions use `set_if_changed`.
5. **Signals of an unmounted component are gone.** Writing one from a detached task, a timer, an API listener or
   a DOM listener that outlived the component panics. Stop those in the effect cleanup (always return the
   `Unsubscribe`, cancel the task, clear the timer).
6. **Hooks order.** No hook inside `if`, `for`, `match`, closures, or after an early return. `use_*` functions of
   this crate are hooks too (`use_node_ref`, `use_t`, `use_x_store`, `use_focusable`, `use_api_event`).
7. **A hook in a loop** in the TS never existed; a component per item did. Keep the per-item component.
8. **Captured props are a snapshot.** A closure handed to a timer, listener or `init()` sees the props of the
   render that created it. For "latest" semantics use `use_latest(value)` and read it when the callback runs
   (the TS used a `latest` ref in the same places).
9. **`WindowLocal` / store re-entrancy.** Do not call handlers or store actions inside `with_mut`; `set_state`
   may be called from a store listener (it is re-entrant), but a `RefCell` borrow of your own may not be held
   while you do.
10. **Not `Send`.** Signals, stores, `Rc`, `NodeRef` operations and `WindowLocal`s live on the UI thread. Do not
    `tokio::spawn` or `std::thread::spawn` UI code; use `spawn` / `rt::spawn_detached`. Blocking work belongs
    behind the API.
11. **Effects order.** Parent effects run before child effects (React: after). See 4.4.
12. **DOM reads are late by one hop.** Between `node.rect().await` and the next line, the user may have moved on:
    re-check the state you depend on after every await (the TS re-checked after every `await` too).
13. **No `event.target`** in rsx handlers (section 6).
14. **`oninput`, not `onchange`**, for React's `onChange` (section 6).
15. **Keys.** Lists without the original `key` lose component state and focus registrations on reorder.
16. **Numbers.** JS numbers are `f64`. Pixel math stays `f64`; counts and indices become `usize` / `i32` with the
    TS's rounding (`Math.round` -> `.round()`, `Math.floor` -> `.floor()`, `| 0` -> `as i32` after `trunc()`).
17. **Strings.** `.length`, `.slice`, `charAt` on text that can hold non-ASCII: JS counts UTF-16 units. Use
    `chars()` where the TS meant characters, and note it when the result can differ.

## 18. Tests

- Pure functions: plain `#[test]`.
- Stores, timers, API listeners, hooks: `crate::testing::ui_test(async { .. })` runs the body inside a window of
  its own with a paused clock; `advance(ms).await` is `vi.advanceTimersByTime(ms)`, `settle().await` lets ready
  tasks run. `ui_test_with_root(Root, async { .. })` mounts a component whose hooks you want to observe (record
  what they return in a `thread_local!` or a store).
- `api_ctx::provide_api(mock)` gives the test window an API. `page::set_search("?overlay=1")` sets its URL.
  `rt::set_system_time(ms)` is `vi.setSystemTime`.
- There is no DOM in unit tests: `dom` writes do nothing, reads answer `None`. Tests of the TS that asserted on
  rendered DOM (`@testing-library/react`, jsdom layout) are ported as far as they test logic; assert on the
  rendered edits with `VirtualDom::rebuild_to_vec()` when the structure matters (see `src/idioms_tests.rs`), and
  list what needed a real layout in your batch's not-ported notes.
- Tests go in `foo_tests.rs` next to the file, as PORTING.md says, with `use crate::testing::*;`.

## 19. Checklist before you hand a file back

- Same elements, classes, attributes and text as the TSX; every `key` kept.
- No `document::eval`, no `use_effect` / `use_memo` / `use_resource`, no plain `static` state.
- Every listener, observer, timer, task and subscription is stopped where the TS stopped it.
- Every API URL in `src` / `url()` goes through `media_url` / `css_url`.
- `cargo check -p playout-ui --message-format=short` passes; your tests run with
  `cargo test -p playout-ui --lib -- <your_module>::`.
