// Generates crates/playout-ui/src/icons.rs from the lucide-react and simple-icons npm packages.
//
//   cd target/tmp/icons-npm
//   npm pack lucide-react@1.64.0 simple-icons@16.36.0      (the versions of upstream/package-lock.json)
//   mkdir lucide simple; tar xzf lucide-react-1.64.0.tgz -C lucide; tar xzf simple-icons-16.36.0.tgz -C simple
//   node tools/gen_icons.mjs <workspace root> [--report]
//
// Only the icons the renderer imports are generated. The packages are read as data (nothing of them is run).
import fs from 'node:fs'
import path from 'node:path'
import vm from 'node:vm'

const root = path.resolve(process.argv[2] ?? '.')
const report = process.argv.includes('--report')
const rendererDir = path.join(root, 'upstream/src/renderer/src')
const npmDir = path.join(root, 'target/tmp/icons-npm')
const lucideEsm = path.join(npmDir, 'lucide/package/dist/esm')
const simpleDir = path.join(npmDir, 'simple/package')
const outFile = path.join(root, 'crates/playout-ui/src/icons.rs')

const LUCIDE_VERSION = JSON.parse(fs.readFileSync(path.join(npmDir, 'lucide/package/package.json'), 'utf8')).version
const SIMPLE_VERSION = JSON.parse(fs.readFileSync(path.join(simpleDir, 'package.json'), 'utf8')).version

// ---- which icons the renderer imports ---------------------------------------------------------------------------
function walk(dir, out = []) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) walk(full, out)
    else if (/\.(ts|tsx)$/.test(entry.name)) out.push(full)
  }
  return out
}
const sources = walk(rendererDir).map((file) => ({ file, text: fs.readFileSync(file, 'utf8') }))

/** Imported name -> files importing it, for one package. Type-only names are skipped. */
const aliased = new Set()
function importsOf(pkg) {
  const names = new Map()
  const re = new RegExp(`import\\s+(type\\s+)?\\{([^}]*)\\}\\s+from\\s+['"]${pkg}['"]`, 'g')
  for (const { file, text } of sources) {
    if (new RegExp(`from\\s+['"]${pkg}['"]`).test(text.replace(re, ''))) {
      throw new Error(`${file}: an import of ${pkg} this script does not understand`)
    }
    for (const match of text.matchAll(re)) {
      if (match[1]) continue
      for (const raw of match[2].split(',')) {
        const item = raw.replace(/\/\/.*$/gm, '').trim()
        if (!item || item.startsWith('type ')) continue
        // `Map as MapIcon`: the icon is generated under lucide's own name; the Rust import renames it the same way.
        const [name, alias] = item.split(/\s+as\s+/)
        if (alias) aliased.add(`${name} as ${alias}`)
        if (!names.has(name)) names.set(name, [])
        names.get(name).push(path.relative(rendererDir, file).replaceAll('\\', '/'))
      }
    }
  }
  return names
}
const lucideImports = importsOf('lucide-react')
const simpleImports = importsOf('simple-icons')

// ---- lucide ------------------------------------------------------------------------------------------------------
const lucideIndex = fs.readFileSync(path.join(lucideEsm, 'lucide-react.mjs'), 'utf8')
const exportFile = new Map()
for (const match of lucideIndex.matchAll(/export \{([^}]*)\} from '\.\/icons\/([^']+)\.mjs';/g)) {
  for (const part of match[1].split(',')) {
    const name = part.trim().replace(/^default as /, '')
    exportFile.set(name, match[2])
  }
}

function lucideData(fileStem) {
  const text = fs.readFileSync(path.join(lucideEsm, 'icons', `${fileStem}.mjs`), 'utf8')
  const start = text.indexOf('const __iconData = ')
  const end = text.indexOf('\n};', start)
  if (start < 0 || end < 0) throw new Error(`${fileStem}: no __iconData`)
  const literal = text.slice(start + 'const __iconData = '.length, end + 2)
  // An object literal of strings and numbers: evaluated in an empty context, with no access to anything.
  return vm.runInNewContext(`(${literal})`, Object.create(null), { timeout: 1000 })
}

const rustStr = (s) => {
  if (/[{}]/.test(s)) throw new Error(`brace in "${s}"`)
  return `"${String(s).replace(/\\/g, '\\\\').replace(/"/g, '\\"')}"`
}
const TAGS = new Set(['path', 'line', 'circle', 'rect', 'ellipse', 'polyline', 'polygon'])

const lucideNames = [...lucideImports.keys()].filter((n) => n !== 'LucideIcon' && n !== 'LucideProps').sort()
const lucideOut = []
const lucideList = []
for (const name of lucideNames) {
  const stem = exportFile.get(name)
  if (!stem) throw new Error(`lucide-react does not export ${name}`)
  const data = lucideData(stem)
  if (data.size !== 24) throw new Error(`${name}: size ${data.size}`)
  const aliases = (data.aliases ?? []).filter((a) => typeof a === 'string' && a.trim() !== '')
  const classes = ['lucide', `lucide-${data.name}`, ...aliases.map((a) => `lucide-${a}`)]
  const baseClass = classes.filter((c, i) => classes.indexOf(c) === i).join(' ')
  const lines = data.node.map((child) => {
    const [tag, attrs, children] = child
    if (!TAGS.has(tag)) throw new Error(`${name}: unexpected <${tag}>`)
    if (children) throw new Error(`${name}: nested children`)
    const parts = Object.entries(attrs)
      .filter(([k]) => k !== 'key')
      .map(([k, v]) => `${rustStr(k)}: ${rustStr(v)}`)
    return `            ${tag} { ${parts.join(', ')} }`
  })
  lucideOut.push(
    `/// lucide \`${data.name}\`.\n` +
      `#[allow(non_snake_case)]\n` +
      `pub fn ${name}(props: IconProps) -> Element {\n` +
      `    lucide_svg(\n        props,\n        ${rustStr(baseClass)},\n        rsx! {\n${lines.join('\n')}\n        },\n    )\n}\n`
  )
  lucideList.push({ name, kebab: data.name })
}

// One table row per icon: an icon imported under two names (AlertTriangle, TriangleAlert) is listed once.
const tableList = [...new Map(lucideList.map((i) => [i.kebab, i])).values()].sort((a, b) => (a.kebab < b.kebab ? -1 : 1))

// ---- simple-icons -----------------------------------------------------------------------------------------------
const simpleJson = JSON.parse(fs.readFileSync(path.join(simpleDir, 'data/simple-icons.json'), 'utf8'))
const bySlug = new Map(simpleJson.map((entry) => [entry.slug, entry]))
const simpleNames = [...simpleImports.keys()].sort()
const simpleOut = []
const simpleList = []
for (const name of simpleNames) {
  if (!/^si[A-Z0-9]/.test(name)) throw new Error(`unexpected simple-icons import ${name}`)
  const slug = name.slice(2).toLowerCase()
  const entry = bySlug.get(slug)
  if (!entry) throw new Error(`simple-icons has no ${slug}`)
  const svg = fs.readFileSync(path.join(simpleDir, 'icons', `${slug}.svg`), 'utf8')
  const d = /<path d="([^"]+)"\/>/.exec(svg)
  if (!d) throw new Error(`${slug}: no path`)
  const constName = `SI_${slug.toUpperCase()}`
  simpleOut.push(
    `    /// \`${name}\`.\n` +
      `    pub const ${constName}: SimpleIcon = SimpleIcon {\n` +
      `        title: ${rustStr(entry.title)},\n        slug: ${rustStr(slug)},\n        hex: ${rustStr(entry.hex)},\n` +
      `        path: ${rustStr(d[1])},\n    };\n`
  )
  simpleList.push({ name, constName, slug })
}

if (report) {
  // Which props the renderer passes to lucide icons (to check the Rust props cover them).
  const props = new Map()
  for (const { text } of sources) {
    for (const name of [...lucideNames, 'Icon']) {
      for (const match of text.matchAll(new RegExp(`<${name}\\b([^>]*?)/?>`, 'g'))) {
        for (const p of match[1].matchAll(/([A-Za-z][\w-]*)=/g)) props.set(p[1], (props.get(p[1]) ?? 0) + 1)
      }
    }
  }
  console.log('aliased imports:', [...aliased])
  console.log('props passed to icons:', Object.fromEntries(props))
}

// ---- the file ---------------------------------------------------------------------------------------------------
const header = `//! The icon set: the replacement of \`lucide-react\` and of the \`simple-icons\` glyphs the renderer draws.
//!
//! GENERATED by \`tools/gen_icons.mjs\` from the npm packages the original depends on. Do not edit by hand: change
//! the generator and run it again (a new icon appears here as soon as a renderer file imports it).
//!
//! - Lucide icons: lucide-react ${LUCIDE_VERSION}, ISC License, Copyright (c) Lucide Icons and Contributors. The icons
//!   Lucide inherited from Feather are MIT licensed, Copyright (c) 2013-present Cole Bemis.
//!   <https://lucide.dev/license>
//! - Brand glyphs: simple-icons ${SIMPLE_VERSION}, CC0 1.0 Universal (the brands' own trademark rules still apply to the
//!   marks themselves). <https://github.com/simple-icons/simple-icons/blob/develop/LICENSE.md>
//!
//! \`crates/playout-ui/UI_PORTING.md\`, section 14, is the specification:
//!
//! \`\`\`ignore
//! use crate::icons::{ChevronDown, X, LucideIcon};
//! rsx! { X { class: "modal__close-icon" }  Check { stroke_width: 3.0 }  ChevronDown { size: 18.0 } }
//! let Icon: LucideIcon = entry.icon;  rsx! { Icon { class: "x" } }
//! svg { view_box: "0 0 24 24", path { d: crate::icons::simple::SI_STEAM.path } }
//! \`\`\`
//!
//! ${lucideList.length} lucide icons, ${simpleList.length} simple-icons glyphs: only what the renderer imports.

use dioxus::prelude::*;

/// The props of every lucide icon (lucide-react's \`LucideProps\`, with its defaults).
#[derive(Props, Clone, PartialEq)]
pub struct IconProps {
    /// \`size\`: the \`width\` and \`height\` attributes.
    #[props(default = 24.0)]
    pub size: f64,
    /// \`color\`: the \`stroke\` attribute.
    #[props(default = "currentColor".to_string(), into)]
    pub color: String,
    /// \`strokeWidth\`.
    #[props(default = 2.0)]
    pub stroke_width: f64,
    /// \`absoluteStrokeWidth\`: keep the stroke \`stroke_width\` pixels thick whatever the size.
    #[props(default)]
    pub absolute_stroke_width: bool,
    /// \`className\`: appended to \`lucide lucide-<name>\`.
    #[props(default, into)]
    pub class: Option<String>,
    /// Everything else (\`aria_label\`, \`role\`, \`title\`, \`style\`, style properties such as \`fill: "none"\`).
    /// PORT-NOTE: lucide-react's \`fill="currentColor"\` prop was the SVG attribute; here \`fill: "currentColor"\` is the
    /// \`fill\` style property (what Dioxus' global attributes offer), which paints the same.
    #[props(extends = GlobalAttributes)]
    pub attributes: Vec<Attribute>,
}

/// An icon held as a value (\`icon: LucideIcon\`, a table of icons): \`let Icon = entry.icon; rsx! { Icon {} }\`.
pub type LucideIcon = fn(IconProps) -> Element;

/// lucide's \`hasA11yProp\`: an \`aria-*\`, \`role\` or \`title\` attribute among the rest props.
fn has_a11y_prop(attributes: &[Attribute]) -> bool {
    attributes
        .iter()
        .any(|attribute| attribute.name.starts_with("aria-") || attribute.name == "role" || attribute.name == "title")
}

/// lucide's \`mergeClasses\`: the non-empty class names, each once, in order.
fn merge_classes(base: &str, class: Option<&str>) -> String {
    let mut merged: Vec<&str> = Vec::new();
    for name in base.split(' ').chain(class.unwrap_or("").split(' ')) {
        if !name.trim().is_empty() && !merged.contains(&name) {
            merged.push(name);
        }
    }
    merged.join(" ")
}

/// What lucide-react's \`Icon\` renders: the \`<svg>\` with lucide's default attributes around the icon's shapes.
/// The rest props come last and win, as \`{...rest}\` did; \`aria-hidden="true"\` is set unless one of them makes the
/// icon accessible.
fn lucide_svg(props: IconProps, base_class: &'static str, shapes: Element) -> Element {
    let IconProps { size, color, stroke_width, absolute_stroke_width, class, attributes } = props;
    let stroke_width = if absolute_stroke_width { stroke_width * 24.0 / size } else { stroke_width };
    let class = merge_classes(base_class, class.as_deref());
    let decorative = !has_a11y_prop(&attributes);
    rsx! {
        svg {
            "xmlns": "http://www.w3.org/2000/svg",
            "width": "{size}",
            "height": "{size}",
            "viewBox": "0 0 24 24",
            "fill": "none",
            "stroke": "{color}",
            "stroke-width": "{stroke_width}",
            "stroke-linecap": "round",
            "stroke-linejoin": "round",
            class: "{class}",
            "aria-hidden": if decorative { "true" },
            ..attributes,
            {shapes}
        }
    }
}

/// Every generated lucide icon with its lucide (kebab-case) name, in name order (an icon imported under two
/// names is listed once).
pub const LUCIDE_ICONS: &[(&str, LucideIcon)] = &[
${tableList.map((i) => `    (${rustStr(i.kebab)}, ${i.name}),`).join('\n')}
];

/// The icon with this lucide (kebab-case) name, among the generated ones.
pub fn lucide_icon_by_name(name: &str) -> Option<LucideIcon> {
    LUCIDE_ICONS.iter().find(|(kebab, _)| *kebab == name).map(|(_, icon)| *icon)
}

`

const simpleModule = `/// The simple-icons glyphs the renderer imports: \`import { siSteam } from 'simple-icons'\` -> \`simple::SI_STEAM\`.
pub mod simple {
    /// One brand glyph (the fields of a simple-icons export the renderer reads).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct SimpleIcon {
        /// The brand's name.
        pub title: &'static str,
        /// The simple-icons slug (\`Platform.icon\`).
        pub slug: &'static str,
        /// The brand colour, six hex digits without the \`#\`.
        pub hex: &'static str,
        /// The \`d\` of the glyph's single \`<path>\`, for a \`0 0 24 24\` view box.
        pub path: &'static str,
    }

${simpleOut.join('\n')}
    /// Every glyph above, in slug order.
    pub const ALL: &[SimpleIcon] = &[
${simpleList.map((i) => `        ${i.constName},`).join('\n')}
    ];

    /// The glyph with this simple-icons slug, among the generated ones.
    pub fn by_slug(slug: &str) -> Option<&'static SimpleIcon> {
        ALL.iter().find(|icon| icon.slug == slug)
    }
}
`

const tests = `
#[cfg(test)]
mod tests {
    use super::*;

    fn render(root: fn() -> Element) -> String {
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        format!("{:?}", dom.rebuild_to_vec())
    }

    #[test]
    fn merge_classes_matches_lucide() {
        assert_eq!(merge_classes("lucide lucide-x", None), "lucide lucide-x");
        assert_eq!(merge_classes("lucide lucide-x", Some("a  b lucide a")), "lucide lucide-x a b");
        assert_eq!(merge_classes("lucide lucide-x", Some("")), "lucide lucide-x");
    }

    #[test]
    fn icons_can_be_looked_up_by_their_lucide_name() {
        assert!(lucide_icon_by_name("gamepad-2").is_some());
        assert!(lucide_icon_by_name("no-such-icon").is_none());
        assert!(LUCIDE_ICONS.windows(2).all(|pair| pair[0].0 != pair[1].0));
    }

    #[test]
    fn an_icon_renders_lucides_svg() {
        fn root() -> Element {
            rsx! {
                Gamepad2 { class: "badge__glyph", size: 18.0, stroke_width: 3.0, absolute_stroke_width: true }
            }
        }
        let edits = render(root);
        assert!(edits.contains("lucide lucide-gamepad-2 badge__glyph"), "{edits}");
        assert!(edits.contains("aria-hidden"), "{edits}");
        assert!(edits.contains("\\"4\\""), "{edits}"); // 3 * 24 / 18
    }

    #[test]
    fn an_accessible_icon_is_not_hidden() {
        let attributes = vec![Attribute::new("aria-label", "Close", None, false)];
        assert!(has_a11y_prop(&attributes));
        assert!(has_a11y_prop(&[Attribute::new("title", "Close", None, false)]));
        assert!(!has_a11y_prop(&[Attribute::new("fill", "none", Some("style"), false)]));
    }

    #[test]
    fn simple_icons_are_found_by_slug() {
        assert_eq!(simple::by_slug("steam"), Some(&simple::SI_STEAM));
        assert_eq!(simple::SI_STEAM.title, "Steam");
        assert_eq!(simple::SI_STEAM.hex.len(), 6);
        assert!(simple::by_slug("nintendo").is_none());
        assert!(simple::ALL.iter().all(|icon| icon.path.starts_with('M') || icon.path.starts_with('m')));
    }
}
`

fs.writeFileSync(outFile, header + lucideOut.join('\n') + '\n' + simpleModule + tests)
console.log(JSON.stringify({ lucide: lucideList.map((i) => i.name), simple: simpleList.map((i) => i.constName) }))
