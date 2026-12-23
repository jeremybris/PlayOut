// Usage: node tools/errs.js <tag> <cargo package args...>      e.g. node tools/errs.js r1 -p playout-shared
// Runs `cargo check --tests` and sorts the compile errors by the batch that owns the file (manifest/batches.json).
// Writes notes/build/<tag>/<batch>.txt and prints a JSON summary on the last line.
const fs=require("fs"),path=require("path"),cp=require("child_process");
const R=path.resolve(__dirname,".."); const [tag,...pk]=process.argv.slice(2);
const batches=JSON.parse(fs.readFileSync(path.join(R,"manifest/batches.json"),"utf8"));
const owner=new Map(); for(const b of batches)for(const u of b.units){ if(u.rs)owner.set(u.rs,b.id); for(const t of u.tests)owner.set(t.rs,b.id); }
const r=cp.spawnSync("cargo",["check","--tests","--message-format=json",...pk],{cwd:R,encoding:"utf8",maxBuffer:1<<30});
const out={}; let total=0; const seen=new Set();
for(const line of r.stdout.split("\n")){ if(!line.startsWith("{"))continue; let m; try{m=JSON.parse(line)}catch{continue}
  if(m.reason!=="compiler-message"||m.message.level!=="error")continue; const msg=m.message; if(!msg.spans.length&&/aborting due to|could not compile/.test(msg.message))continue;
  const sp=msg.spans.find(s=>s.is_primary)||msg.spans[0]; let f=sp?sp.file_name.replace(/\\/g,"/"):"(no file)"; if(path.isAbsolute(f))f=path.relative(R,f).replace(/\\/g,"/");
  const key=f+":"+(sp?sp.line_start:0)+":"+msg.message; if(seen.has(key))continue; seen.add(key);
  const id=owner.get(f)||("misc:"+(f.split("/")[1]||"workspace")); (out[id]??=[]).push(msg.rendered||msg.message); total++; }
const dir=path.join(R,"notes/build",tag); fs.rmSync(dir,{recursive:true,force:true}); fs.mkdirSync(dir,{recursive:true});
const list=[]; for(const [id,errs] of Object.entries(out)){ const fn=id.replace(/[:\/]/g,"_")+".txt"; fs.writeFileSync(path.join(dir,fn),errs.join("\n")); list.push({id,errors:errs.length,file:`notes/build/${tag}/${fn}`}); }
list.sort((a,b)=>b.errors-a.errors);
if(r.status!==0&&total===0){ fs.writeFileSync(path.join(dir,"_cargo_stderr.txt"),r.stderr); list.push({id:"misc:workspace",errors:1,file:`notes/build/${tag}/_cargo_stderr.txt`}); total=1; }
console.log(JSON.stringify({ok:r.status===0,total,batches:list}));
