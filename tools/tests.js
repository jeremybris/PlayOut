// Usage: node tools/tests.js <tag> [--jobs N] [--only <batch id>]... <cargo args...>
//   e.g. node tools/tests.js t1 -p playout-shared -p playout-core -p playout-ui --lib
// Builds the test programs once, then runs every test, split by the batch that owns it (manifest/batches.json), several
// batches at a time in separate processes. A test that failed or never finished is run again alone, so that a busy
// machine is not reported as a failure ("flaky" = failed in the crowd, passed alone).
// Writes notes/build/<tag>/tests_<batch>.txt for each batch with failures; prints a JSON summary on the last line.
const fs = require("fs"), path = require("path"), cp = require("child_process");
const R = path.resolve(__dirname, "..");
const argv = process.argv.slice(2), tag = argv.shift(), only = [], cargo = [];
let jobs = 6;
while (argv.length) {
  const a = argv.shift();
  if (a === "--jobs") jobs = +argv.shift(); else if (a === "--only") only.push(argv.shift()); else cargo.push(a);
}
const GROUP_MS = 240000, ALONE_MS = 60000, THREADS = 4;
const dir = path.join(R, "notes/build", tag);
fs.rmSync(dir, { recursive: true, force: true }); fs.mkdirSync(dir, { recursive: true });
const fileOf = id => `notes/build/${tag}/tests_${id.replace(/[:\/]/g, "_")}.txt`;
const finish = o => { console.log(JSON.stringify(o)); process.exit(0); };

// module path -> owning batch, per crate
const owner = {};
for (const b of JSON.parse(fs.readFileSync(path.join(R, "manifest/batches.json"), "utf8")))
  for (const f of b.units.flatMap(u => [u.rs, ...u.tests.map(t => t.rs)]).filter(Boolean)) {
    const m = /^crates\/([^/]+)\/src\/(.*)\.rs$/.exec(f); if (!m) continue;
    const mod = m[2].split("/").filter((s, i, a) => !(i === a.length - 1 && (s === "mod" || s === "lib"))).join("::");
    (owner[m[1].replace(/-/g, "_")] ??= new Map()).set(mod, b.id);
  }
const ownerOf = (crate, test) => {
  const seg = test.split("::");
  for (let n = seg.length - 1; n > 0; n--) { const id = owner[crate]?.get(seg.slice(0, n).join("::")); if (id) return id; }
  return "misc:" + crate.replace(/_/g, "-");
};

let t0 = Date.now();
const b = cp.spawnSync("cargo", ["test", "--no-run", "--message-format=json", ...cargo], { cwd: R, encoding: "utf8", maxBuffer: 1 << 30 });
const buildSeconds = Math.round((Date.now() - t0) / 1000);
if (b.status !== 0) {
  fs.writeFileSync(path.join(dir, "_cargo_stderr.txt"), b.stderr);
  finish({ ok: false, built: false, buildSeconds, passed: 0, failed: 0, batches: [], stderr: `notes/build/${tag}/_cargo_stderr.txt` });
}
const exes = b.stdout.split("\n").filter(l => l.startsWith("{")).map(l => JSON.parse(l))
  .filter(m => m.reason === "compiler-artifact" && m.profile.test && m.executable)
  .map(m => ({ exe: m.executable, crate: m.target.name.replace(/-/g, "_"), dir: path.dirname(m.manifest_path) }));

const run = (x, args, ms) => new Promise(done => {
  const p = cp.spawn(x.exe, args, { cwd: x.dir, env: { ...process.env, CARGO_MANIFEST_DIR: x.dir }, windowsHide: true, stdio: ["ignore", "pipe", "pipe"] });
  let out = "", timedOut = false;
  p.stdout.on("data", d => (out += d)); p.stderr.on("data", d => (out += d));
  const t = setTimeout(() => { timedOut = true; p.kill(); }, ms);
  p.on("error", e => (out += e)); p.on("close", code => { clearTimeout(t); done({ out, code, timedOut }); });
});
const pool = async (items, n, f) => { let i = 0; await Promise.all(Array.from({ length: n }, async () => { while (i < items.length) await f(items[i++]); })); };

(async () => {
  t0 = Date.now();
  const groups = [];
  for (const x of exes) {
    const l = await run(x, ["--list"], 60000), by = {};
    for (const m of l.out.matchAll(/^(.+): test\r?$/gm)) (by[ownerOf(x.crate, m[1])] ??= []).push(m[1]);
    for (const [id, tests] of Object.entries(by)) if (!only.length || only.includes(id))
      for (let i = 0; i < tests.length; i += 50) groups.push({ x, id, tests: tests.slice(i, i + 50) }); // command-line length limit
  }
  groups.sort((a, b) => b.tests.length - a.tests.length);
  let passed = 0, ignored = 0; const redo = [], flaky = [], fails = {}, slow = [];
  await pool(groups, jobs, async g => {
    const s = Date.now(), r = await run(g.x, ["--exact", "--test-threads=" + THREADS, ...g.tests], GROUP_MS);
    if (Date.now() - s > 60000) slow.push(`${g.id} ${Math.round((Date.now() - s) / 1000)}s`);
    // Test output can share a line with a result, so look each name up in the summary-style lines.
    const res = new Map([...r.out.matchAll(/^test (\S+)(?: - should panic)? \.\.\. (ok|ignored|FAILED)/gm)].map(m => [m[1], m[2]]));
    for (const t of g.tests) { const v = res.get(t); if (v === "ok") passed++; else if (v === "ignored") ignored++; else redo.push({ ...g, t }); }
  });
  await pool(redo, Math.min(jobs, 4), async g => {
    const r = await run(g.x, ["--exact", "--test-threads=1", "--nocapture", g.t], ALONE_MS);
    if (r.code === 0 && /\b1 passed/.test(r.out)) { passed++; flaky.push(g.t); return; }
    (fails[g.id] ??= []).push(`==== ${g.x.crate} ${g.t}${r.timedOut ? `  (did not finish in ${ALONE_MS / 1000} s)` : r.code === 101 ? "" : `  (exit code ${r.code})`}\n${r.out.slice(-6000)}`);
  });
  const batches = Object.entries(fails).map(([id, f]) => { fs.writeFileSync(path.join(R, fileOf(id)), f.join("\n\n")); return { id, failed: f.length, file: fileOf(id) }; }).sort((a, b) => b.failed - a.failed);
  const failed = batches.reduce((n, b) => n + b.failed, 0);
  finish({ ok: failed === 0, built: true, buildSeconds, runSeconds: Math.round((Date.now() - t0) / 1000), passed, failed, ignored, flaky, slow, batches });
})();
