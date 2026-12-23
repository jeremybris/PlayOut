// Usage: node tools/run-mock.js <new folder for profile and logs> <seconds> [extra switches, e.g. --screen=detail --screenshot=C:\x.png]
// The only way an automated run may start playout.exe: always with --mock, --windowed and a throwaway --user-data-dir.
// A normal start creates folders in the user's Documents, opens a port and triggers a firewall prompt.
// Stops the program (that process tree only) after <seconds>, or at once if its log does not say it runs with mock data.
const fs = require("fs"), path = require("path"), cp = require("child_process");
const [out, secs, ...extra] = process.argv.slice(2);
if (!out || !(+secs > 0)) { console.error("usage: node tools/run-mock.js <new folder> <seconds> [switches]"); process.exit(2); }
if (extra.some(a => !a.startsWith("--") || /^--(user-data-dir|autostart|stream-launch|scan)/.test(a))) { console.error("switch not allowed"); process.exit(2); }
const dir = path.resolve(out), data = path.join(dir, "data"), log = path.join(data, "logs", "main.log");
if (fs.existsSync(data)) { console.error(data + " exists: use a new folder"); process.exit(2); }
fs.mkdirSync(data, { recursive: true });
const exe = path.resolve(__dirname, "..", process.env.PLAYOUT_EXE || "target/debug/playout.exe");
const err = fs.openSync(path.join(dir, "stderr.txt"), "w");
const p = cp.spawn(exe, ["--mock", "--windowed", "--user-data-dir=" + data, ...extra], { cwd: dir, stdio: ["ignore", err, err] });
const kill = why => { if (p.exitCode === null) { cp.spawnSync("taskkill", ["/PID", String(p.pid), "/T", "/F"]); console.log("stopped: " + why); } };
const text = f => { try { return fs.readFileSync(f, "utf8"); } catch { return ""; } };
const t0 = Date.now(); let ok = false;
const tick = setInterval(() => {
  const line = text(log).split("\n").find(l => /PlayOut .* starting/.test(l));
  if (line && !/mock: true/.test(line)) return kill("NOT RUNNING WITH MOCK DATA");
  ok ||= !!line;
  if (Date.now() - t0 > secs * 1000) kill(`${secs} s are over`);
}, 200);
p.on("exit", code => {
  clearInterval(tick);
  console.log(JSON.stringify({ pid: p.pid, exitCode: code, ranSeconds: Math.round((Date.now() - t0) / 1000), startedWithMock: ok, log, stderr: path.join(dir, "stderr.txt") }));
  for (const l of (text(log) + text(path.join(dir, "stderr.txt"))).split("\n")) if (/panick|\[error\]|cannot start/i.test(l)) console.log("  " + l.slice(0, 400));
});
