'use strict';
// Trusted metadata-only resolver. Never require/import installed package code.
const fs = require('node:fs'), path = require('node:path');
const {createRequire, isBuiltin} = require('node:module');
const {createHash} = require('node:crypto');
const repo = fs.realpathSync(process.argv[1]);
const names = JSON.parse(process.argv[2]);
const within = (p, root) => p === root || p.startsWith(root + path.sep);
const excluded = new Set();
const roots = new Map(), packages = [], entries = Object.create(null), modules = Object.create(null);
let totalFiles = 0, totalBytes = 0;
function fail(message) { throw new Error(message); }
function packageRoot(file) {
  for (let dir = path.dirname(file); ; dir = path.dirname(dir)) {
    const p = path.join(dir, 'package.json');
    if (fs.existsSync(p)) { const m=JSON.parse(fs.readFileSync(p,'utf8')); if (typeof m.name==='string' && typeof m.version==='string') return fs.realpathSync(dir); }
    if (path.dirname(dir) === dir) fail('package.json missing for resolved package');
  }
}
function resolve(name, from) {
  if (isBuiltin(name)) fail('built-in modules are not packages: ' + name);
  try { return fs.realpathSync(createRequire(path.join(from, '__snail_resolve.cjs')).resolve(name)); }
  catch { fail('package ' + name + ' not found (looked in: ' + from + ')'); }
}
function inspectTree(dir, root) {
  for (const item of fs.readdirSync(dir, {withFileTypes:true})) {
    if (++totalFiles > 30000) fail('package file limit exceeded');
    if (item.name === 'node_modules' || item.name === '.git') { excluded.add(path.join(dir,item.name)); continue; }
    const file = path.join(dir, item.name);
    if (item.name.endsWith('.node') || item.name === 'binding.gyp') fail('native addon not supported: ' + root);
    if (item.isSymbolicLink()) {
      const target = fs.realpathSync(file);
      if (!within(target, root)) fail('package symlink outside resolved root not supported');
      // Refuse directory symlinks to avoid cycles/uninspected files.
      if (fs.statSync(target).isDirectory()) fail('package directory symlink not supported');
      if (target.endsWith('.node')) fail('native addon not supported: ' + root);
    } else if (item.isDirectory()) inspectTree(file, root);
  }
}
function visit(name, file, dependency) {
  const root = packageRoot(file);
  if (within(repo, root)) fail('resolved package root overlaps target repository: ' + name);
  if (roots.has(root)) return root;
  if (roots.size >= 128) fail('package dependency limit exceeded');
  const metadata = JSON.parse(fs.readFileSync(path.join(root, 'package.json'), 'utf8'));
  if (typeof metadata.version !== 'string') fail('package version missing: ' + name);
  if (['preinstall','install','postinstall'].some(k => metadata.scripts?.[k])) fail('native addon not supported: install-built package ' + name);
  roots.set(root, metadata);
  packages.push({name, version:metadata.version, root, dependency});
  inspectTree(root, root);
  return root;
}
try {
  for (const name of names) {
    const file = resolve(name, repo);
    const root = visit(name, file, false);
    entries[name] = file;
    const explicit = packages.find(p => p.name === name && p.root === root);
    if (explicit) explicit.dependency = false;
    else packages.push({name, version:roots.get(root).version, root, dependency:false});
  }
  for (const request of JSON.parse(process.argv[3] || '[]')) {
    const file=resolve(request.name,request.from);
    visit(request.name,file,false);
    entries[request.key]=file;
  }
  function moduleFile(file) {
    if (Object.hasOwn(modules, file)) return;
    if (Object.keys(modules).length >= 4096) fail('package module limit exceeded');
    if (![...roots.keys()].some(root => within(file, root) && !path.relative(root, file).split(path.sep).includes('node_modules'))) fail('module outside resolved dependency dirs: ' + file);
    if (file.endsWith('.node')) fail('native addon not supported: ' + file);
    const source = fs.readFileSync(file, 'utf8');
    totalBytes += Buffer.byteLength(source);
    if (totalBytes > 16 * 1024 * 1024) fail('package source limit exceeded');
    const metadataFiles = []; for (let dir=path.dirname(file); within(dir,packageRoot(file)); dir=path.dirname(dir)) { const p=path.join(dir,'package.json'); if(fs.existsSync(p)) metadataFiles.push(fs.realpathSync(p)); if(dir===packageRoot(file))break; }
    const item = modules[file] = {source, metadata:metadataFiles, filename:path.relative(packageRoot(file),file).split(path.sep).join('/'), json:file.endsWith('.json'), errors:Object.create(null), requires:Object.create(null)};
    if (item.json) { JSON.parse(source); return; }
    if (!/\.(?:c?js)$/.test(file) || roots.get(packageRoot(file))?.type === 'module' && !file.endsWith('.cjs')) fail('only CommonJS packages are supported: ' + file);
    new (require('node:vm').Script)('(function(exports,require,module,__filename,__dirname,global){\n' + source.replace(/^#![^\n]*/, '') + '\n})');
    // This is discovery only, never admission of submitted code. False positives
    // in comments are harmless. Undiscovered/computed calls fail closed locally.
    const req = createRequire(file);
    for (const match of source.matchAll(/\brequire\s*\(\s*(['"])([^'"\r\n]+)\1\s*\)/g)) {
      const name = match[2];
      if (isBuiltin(name)) { item.requires[name] = null; item.errors[name] = 'package ' + roots.get(packageRoot(file)).name + ' requires built-in ' + name.replace(/^node:/,'') + ' (not supported)'; continue; }
      let resolved;
      try { resolved = fs.realpathSync(req.resolve(name)); } catch { item.requires[name] = null; continue; }
      item.requires[name] = resolved;
      try {
        if (![...roots.keys()].some(root => within(resolved,root) && !path.relative(root,resolved).split(path.sep).includes('node_modules'))) {
          const base = name.startsWith('@') ? name.split('/').slice(0,2).join('/') : name.split('/')[0];
          const owner = roots.get(packageRoot(file));
          if (!Object.hasOwn({...owner?.dependencies,...owner?.optionalDependencies},base)) fail('package dependency not declared: ' + name);
          visit(base,resolved,true);
        }
        moduleFile(resolved);
      } catch(e) { modules[resolved] = {error:String(e.message), requires:{}}; }
    }
  }
  for (const file of Object.values(entries)) moduleFile(file);
  let lockfile = null;
  for (let dir = repo; ; dir = path.dirname(dir)) {
    lockfile = ['package-lock.json','pnpm-lock.yaml','yarn.lock'].map(n => path.join(dir,n)).find(p => fs.existsSync(p));
    if (lockfile || path.dirname(dir) === dir) break;
  }
  if (lockfile) lockfile = fs.realpathSync(lockfile);
  if (lockfile && fs.statSync(lockfile).size > 16 * 1024 * 1024) fail('package lockfile limit exceeded');
  const lockfile_hash = lockfile ? createHash('sha256').update(fs.readFileSync(lockfile)).digest('hex') : null;
  packages.sort((a,b) => a.name.localeCompare(b.name) || a.root.localeCompare(b.root));
  for (const p of packages) p.lockfile_hash = lockfile_hash;
  const read_allowlist = [...roots.keys(), ...(lockfile ? [lockfile] : [])].sort();
  console.log(JSON.stringify({provenance:{packages, lockfile:lockfile || null, lockfile_hash, read_allowlist, excluded_read_dirs:[...excluded].sort()}, entries, modules}));
} catch(e) { console.log(JSON.stringify({error:String(e.message)})); }
