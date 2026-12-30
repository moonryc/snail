'use strict';
// The candidate realm receives no host object/function, including callbacks,
// promises, exceptions, timers, mocks, or input prototypes. Private bridge calls
// return JSON strings only. Capture host primordials before evaluating source.
const bind = (f, self) => Function.prototype.bind.call(f, self);
const A = Array, O = Object, N = Number, S = String, D = Date, E = Error, SetCtor = Set;
const apply = Reflect.apply, create = O.create, keys = O.keys, entries = O.entries;
const fromEntries = O.fromEntries, getProto = O.getPrototypeOf, symbols = O.getOwnPropertySymbols;
const descriptor = O.getOwnPropertyDescriptor, is = O.is, hasOwn = O.hasOwn;
const isArray = A.isArray, from = A.from;
const hostObjectPrototype=O.prototype, hostArrayPrototype=A.prototype, hostDatePrototype=D.prototype;
const ownNames=O.getOwnPropertyNames, extensible=O.isExtensible, WeakMapCtor=WeakMap;
const weakHas=Function.prototype.call.bind(WeakMapCtor.prototype.has), weakGet=Function.prototype.call.bind(WeakMapCtor.prototype.get), weakSet=Function.prototype.call.bind(WeakMapCtor.prototype.set);
const arraySlice=Function.prototype.call.bind(A.prototype.slice);
const stringSlice=Function.prototype.call.bind(S.prototype.slice);
const repeat = Function.prototype.call.bind(S.prototype.repeat);
const push = Function.prototype.call.bind(A.prototype.push);
const sort = Function.prototype.call.bind(A.prototype.sort);
const arrayMap = Function.prototype.call.bind(A.prototype.map);
const setHas = Function.prototype.call.bind(SetCtor.prototype.has);
const setAdd = Function.prototype.call.bind(SetCtor.prototype.add);
const setDelete = Function.prototype.call.bind(SetCtor.prototype.delete);
const dateTime = Function.prototype.call.bind(D.prototype.getTime);
const objectTag = Function.prototype.call.bind(O.prototype.toString);
const imul = Math.imul, min = Math.min, max = Math.max, isNaN = N.isNaN;
const finite = N.isFinite, safeInteger = N.isSafeInteger;
const parse = JSON.parse, stringify = JSON.stringify;
const charCodeAt = Function.prototype.call.bind(S.prototype.charCodeAt);
const bufferFrom = bind(Buffer.from, Buffer);
const bufferString = Function.prototype.call.bind(Buffer.prototype.toString);
const clock = bind(process.hrtime.bigint, process.hrtime);
const write = bind(process.stdout.write, process.stdout), exit = bind(process.exit, process);
const environment = process.env, version = process.version, platform = process.platform;
const hostSetTimeout = setTimeout, hostClearTimeout = clearTimeout;
const hostSetImmediate = setImmediate;
const PromiseCtor = Promise;
const promiseThen = Function.prototype.call.bind(PromiseCtor.prototype.then);
const promiseResolve = bind(PromiseCtor.resolve, PromiseCtor);
const fsRead = require('node:fs').readFileSync;
const isProxy = require('node:util').types.isProxy;
const vm = require('node:vm'), Script = vm.Script;
const createContext = bind(vm.createContext, vm), runInContext = bind(vm.runInContext, vm);
const runScript = Function.prototype.call.bind(Script.prototype.runInContext);
const createHash = require('node:crypto').createHash;
const hashPrototype = getProto(createHash('sha256'));
const hashUpdate = Function.prototype.call.bind(hashPrototype.update);
const hashDigest = Function.prototype.call.bind(hashPrototype.digest);
const createInterface = require('node:readline').createInterface;
const on = Function.prototype.call.bind(require('node:events').EventEmitter.prototype.on);
const plan = parse(fsRead(process.argv[2], 'utf8'));
const source = fsRead(process.argv[3], 'utf8');
const reply = value => write(stringify(value) + '\n');
const digestText = text => { const h = createHash('sha256'); hashUpdate(h, text); return hashDigest(h, 'hex'); };
const digest = value => digestText(stringify(value));
let violation = null, current = null, sequence = 0;
let script, compiledSource;
try {
  const strip = require('node:module').stripTypeScriptTypes;
  compiledSource = plan.language === 'ts' ? strip(source, {mode:'strip'}) : source;
  if(!plan.module_context?.module) script = new Script(`${compiledSource}\n;${plan.entry}`, {filename: process.argv[3]});
} catch (error) {
  reply({unsupported:error.code === 'ERR_UNSUPPORTED_TYPESCRIPT_SYNTAX', error:`${error.name}: ${error.message}`});
  exit(0);
}

// This factory and every reachable function/object it installs are realm-local.
// The host bridge remains in a strict lexical closure, never a global/property.
const bootstrap = `((bridge, info, factories) => {
  'use strict';
  const parse = JSON.parse, stringify = JSON.stringify, apply = Reflect.apply, define = Object.defineProperty, keys = Object.keys, is = Object.is;
  const ArrayCtor = Array, ObjectCtor = Object, DateCtor = Date, NumberCtor = Number;
  const StringCtor = String, BigIntCtor = BigInt, ErrorCtor = Error;
  const fromCharCode = String.fromCharCode, parseIntFn = Number.parseInt;
  const slice = Function.prototype.call.bind(String.prototype.slice);
  const P = Promise, resolve = P.resolve.bind(P);
  const then = Function.prototype.call.bind(P.prototype.then);
  const freeze = Object.freeze;
  function request(op, ...args) {
    const result = parse(bridge(op, ...args));
    if (!result.ok) throw new ErrorCtor(result.error);
    return result.value;
  }
  function deny(name) { request('deny', name); throw new ErrorCtor('not supported: ' + name); }
  const packageErrors = new WeakSet();
  const weakAdd = Function.prototype.call.bind(WeakSet.prototype.add), weakHas = Function.prototype.call.bind(WeakSet.prototype.has);
  function packageFailure(message) { const error=new ErrorCtor(message); weakAdd(packageErrors,error); return error; }
  // These primitives can schedule work outside the tracked realm timers.
  for(const name of ['SharedArrayBuffer','FinalizationRegistry','WeakRef']) {
    define(globalThis,name,{get:()=>deny('host scheduling primitive: '+name),configurable:false});
  }
  for(const name of ['wait','waitAsync']) {
    define(Atomics,name,{get:()=>deny('host scheduling primitive: Atomics.'+name),configurable:false});
  }
  const runtime = parse(info), cache = Object.create(null);
  const own = Object.hasOwn, descriptors = runtime.modules;
  function load(id) {
    if (own(cache,id)) return cache[id].exports;
    if (descriptors[id]?.error) throw packageFailure('package module not supported: '+descriptors[id].error);
    if (!own(factories,id)) throw packageFailure('package module not supported: unavailable');
    const module = {exports:{}}; cache[id] = module;
    const item = descriptors[id];
    const localRequire = name => {
      if (typeof name === 'string' && own(item.errors || {},name)) throw packageFailure(item.errors[name]);
      if (typeof name !== 'string' || !own(item.requires,name) || item.requires[name] === null)
        throw packageFailure('package dependency not supported: ' + StringCtor(name));
      return load(item.requires[name]);
    };
    try { apply(factories[id], module.exports, [module.exports,localRequire,module,item.filename,item.dirname,globalThis]); }
    catch (e) { delete cache[id]; throw e; }
    return module.exports;
  }
  const virtuals=runtime.imports || {};
  for(const name of keys(virtuals)) { for(const key of keys(virtuals[name])) freeze(virtuals[name][key]); freeze(virtuals[name]); }
  freeze(virtuals);
  const require = name => {
    if(typeof name === 'string' && own(virtuals,name)) return virtuals[name];
    if (typeof name !== 'string' || !own(runtime.entries,name)) return deny('dependency not allowlisted: ' + StringCtor(name));
    return load(runtime.entries[name]);
  };
  define(globalThis, 'require', {value:require});
  define(globalThis, 'console', {value:freeze({log(){}, error(){}, warn(){}})});
  define(globalThis, 'setTimeout', {value:(callback, delay, ...args) => {
    if (typeof callback !== 'function') throw new ErrorCtor('timer requires a function');
    return request('timer', callback, args, NumberCtor(delay) || 0);
  }});
  define(globalThis, 'clearTimeout', {value:id => request('clearTimer', id)});
  define(globalThis, 'setInterval', {value:() => deny('background intervals')});
  define(globalThis, 'clearInterval', {value:id => request('clearTimer', id)});
  define(globalThis, 'fetch', {value:async () => deny('network access (fetch)')});
  const env = {}; define(env, 'TZ', {get:() => request('tz')}); freeze(env);
  define(globalThis, 'process', {value:freeze({env, version:runtime.version, platform:runtime.platform, getBuiltinModule:require})});
  function decode(t) {
    switch(t[0]) {
      case 'undefined': return undefined;
      case 'null': return null;
      case 'number': return NumberCtor(t[1]);
      case 'boolean': return t[1] === 'true';
      case 'bigint': return BigIntCtor(t[1]);
      case 'string:utf16le': {
        let result = '';
        for (let i=0;i<t[1].length;i+=4) result += fromCharCode(parseIntFn(slice(t[1],i+2,i+4)+slice(t[1],i,i+2),16));
        return result;
      }
      case 'date': return new DateCtor(decode(t[1]));
      case 'array': {
        const result = new ArrayCtor(t[1].length);
        for(let i=0;i<t[1].length;i++) if(t[1][i][0] !== 'hole') define(result,i,{value:decode(t[1][i]),enumerable:true,writable:true,configurable:true});
        return result;
      }
      case 'object': {
        const result = new ObjectCtor();
        for(let i=0;i<t[1].length;i++) define(result,decode(t[1][i][0]),{value:decode(t[1][i][1]),enumerable:true,writable:true,configurable:true});
        return result;
      }
      default: throw new ErrorCtor('invalid tagged input');
    }
  }
  // Generated inputs use compact JSON with escaped string leaves and tagged
  // exceptional scalars. Parse directly into this realm: no host prototypes,
  // callbacks, or enormous intermediate canonical trees cross the boundary.
  function unpack(v) {
    if (typeof v === 'string' && slice(v,0,1)==='\u0000') {
      const tag = slice(v,1,2), text = slice(v,2);
      if(tag==='s') return text;
      if(tag==='n') return NumberCtor(text);
      if(tag==='u') return undefined;
      if(tag==='d') return new DateCtor(NumberCtor(text));
      throw new ErrorCtor('invalid input encoding');
    }
    if(v!==null && typeof v==='object') {
      const names=keys(v);
      for(let i=0;i<names.length;i++) { const k=names[i],next=unpack(v[k]); if(!is(next,v[k])) define(v,k,{value:next,enumerable:true,writable:true,configurable:true}); }
    }
    return v;
  }
  return {
    preload() { for (const name of keys(runtime.entries)) require(name); },
    loaded() { return stringify(keys(cache)); },
    args(encoded, mocksEncoded, token, plain) {
      const args = plain ? parse(encoded) : unpack(parse(encoded)), mocks = parse(mocksEncoded);
      for(let i=0;i<mocks.length;i++) {
        const mock = mocks[i];
        const spy = (...values) => {
          if (mock.batch_of) {
            const result = new ArrayCtor(values[0].length);
            for(let j=0;j<values[0].length;j++) { request('mock',token,mock.batch_of,[values[0][j]]); define(result,j,{value:decode(mock.returns),enumerable:true,writable:true,configurable:true}); }
            return result;
          }
          request('mock',token,mock.name,values); return decode(mock.returns);
        };
        define(args,args.length,{value:mock.asynchronous ? async (...values)=>{ const value=spy(...values); if(mock.delay_ms) await new P(done=>request('timer',done,[],mock.delay_ms)); return value; } : spy,enumerable:true,writable:true,configurable:true});
      }
      return args;
    },
    invoke(fn, args, token) {
      const finish = (value, kind) => { if ((kind==='throw'||kind==='reject') && value && (typeof value==='object'||typeof value==='function') && weakHas(packageErrors,value)) request('package-error',StringCtor(value.message)); return request('complete',token,value,kind); };
      try {
        const value = apply(fn,undefined,args);
        // Never await a realm thenable in the host: its .then would receive
        // host resolve/reject functions. These callbacks/promises are local.
        let hasThen;
        try {hasThen=value!==null && (typeof value==='object'||typeof value==='function') && typeof value.then === 'function';}
        catch (_) {request('unsupported-return');}
        if(hasThen) then(resolve(value),v=>finish(v,'resolve'),e=>finish(e,'reject'));
        else finish(value,'return');
      } catch(error) { finish(error,'throw'); }
    }
  };
})`;
const context = createContext(create(null), {codeGeneration:{strings:false,wasm:false}});
const realmObjectPrototype=runInContext('Object.prototype',context);
const realmArrayPrototype=runInContext('Array.prototype',context), realmDatePrototype=runInContext('Date.prototype',context);
const timers = create(null);
function bridge(op, ...args) {
  try {
    let value = null;
    if(op === 'deny' || op === 'package-error') { violation = S(args[0]); }
    else if(op === 'tz') value = environment.TZ;
    else if(op === 'timer') {
      const id = ++sequence;
      timers[id] = hostSetTimeout(() => {
        delete timers[id];
        try { apply(args[0],undefined,args[1]); } catch (_) { violation = 'timer callback failed'; }
      }, args[2]);
      value = id;
    } else if(op === 'clearTimer') { hostClearTimeout(timers[args[0]]); delete timers[args[0]]; }
    else if(op === 'unsupported-return') {violation='unsupported then accessor';throw new E(violation);}
    else if(op === 'mock') {
      if(!current || current.completed || current.token!==args[0]) throw new E('mock called outside its invocation');
      push(current.calls,[args[1],canonical(args[2])]);
    } else if(op === 'complete') {
      if(!current || current.token !== args[0] || current.completed) throw new E('invalid completion');
      current.ns = clock() - current.start;
      current.value = args[1]; current.kind = args[2]; current.completed = true;
      current.resolve(); // A host promise resolved with no realm value.
    } else throw new E('unknown bridge operation');
    return stringify({ok:true,value});
  } catch(error) {
    violation ||= 'realm bridge failure';
    return stringify({ok:false,error:'realm bridge failure'});
  }
}
// Compile installed source only into realm-local module factories. Neither host
// require nor host objects are passed to the package or submitted function.
const packageModules = plan.package_modules || {}, moduleInfo = create(null);
let factorySource = '({';
for (const id of keys(packageModules)) {
  const item = packageModules[id];
  moduleInfo[id] = {requires:item.requires, errors:item.errors, error:item.error, filename:item.filename, dirname:require('node:path').posix.dirname(item.filename || '.')};
  if (item.error) continue;
  const body = item.json ? 'module.exports=JSON.parse(' + stringify(item.source) + ');' : item.source.replace(/^#![^\n]*/, '');
  factorySource += '[' + stringify(id) + ']:function(exports,require,module,__filename,__dirname,global){\n' + body + '\n},';
}
factorySource += '})';
const factories = runScript(new Script(factorySource),context,{timeout:500});
const api = runInContext(bootstrap,context)(bridge,stringify({version,platform,entries:plan.package_entries || {},modules:moduleInfo,imports:plan.imports || {}}),factories);
try { api.preload(); } catch (e) { reply({ready:false,error:S(e.message)}); exit(0); }
if (plan.package_discovery) { reply({loaded:parse(api.loaded())}); exit(0); }
reply({ready:true});
// Native namespaces and live bindings stay inside the existing realm. Package
// imports keep the established realm-local CommonJS loader; no host exports or
// callbacks are introduced into source modules.
async function moduleEntry() {
  const data=plan.module_context, cache=new Map();
  const root=new vm.SourceTextModule(compiledSource+'\n;export {'+plan.entry+' as __entry};',{context,identifier:data.root});
  await root.link((name,from)=> {
    const target=data.imports[from.identifier]?.[name];
    if(target?.kind!=='relative') throw new E('module is not in the admitted import graph: '+name);
    if(!cache.has(target.id)) {
      const item=data.modules[target.id];
      if(!item) throw new E('relative module missing from source snapshot');
      cache.set(target.id,new vm.SourceTextModule(item.source,{context,identifier:target.id}));
    }
    return cache.get(target.id);
  });
  await root.evaluate({timeout:500});
  return root.namespace.__entry;
}
let fn = null;
const numberEdges = [0,-0,NaN,Infinity,-Infinity,1,-1,N.MAX_SAFE_INTEGER,N.MIN_SAFE_INTEGER,2**53,0.1,-0.1,0.5,-0.5,2**31,-(2**31),(2**31)-1,-(2**31)-1];
const numberDomains = {any:numberEdges,finite:[],integer:[]};
for(let i=0;i<numberEdges.length;i++) {const x=numberEdges[i];if(finite(x)) push(numberDomains.finite,x);if(safeInteger(x) && !is(x,-0)) push(numberDomains.integer,x);}
const stringEdges = ['', 'a', 'e\u0301','é','😀','👩‍👩‍👧‍👦','שלום','مرحبا','\u0000','𝒜','\ud800'];
const dateEdges = ['2024-03-10T06:59:59Z','2024-03-10T07:00:00Z','2024-11-03T05:59:59Z','2024-11-03T06:00:00Z','2000-02-29T00:00:00Z','1970-01-01T00:00:00Z','invalid'];
function infer(v) {
  if(v === null) return {type:'null'};
  if(isArray(v)) return {type:'array',items:infer(v.length?v[0]:0)};
  if(typeof v === 'object') return {type:'object',fields:fromEntries(arrayMap(keys(v), k=>[k,infer(v[k])]))};
  return {type:typeof v};
}
function normalized(t) {
  if(t.type === 'number') return {...t,domain:t.domain ?? 'any'};
  if(t.type === 'array') return {...t,items:normalized(t.items)};
  if(t.type === 'nullable' || t.type === 'optional') return {...t,of:normalized(t.of)};
  if(t.type === 'object') return {...t,fields:fromEntries(arrayMap(entries(t.fields),([k,v])=>[k,normalized(v)]))};
  return t;
}
const types = arrayMap(plan.inputs.types ?? arrayMap(plan.inputs.cases[0]?.args ?? [],infer),normalized);
// Non-edge number/string generation is JSON-native (no -0/nonfinite/NUL
// tags). Skip the exceptional-scalar codec for these common benchmark shapes.
// Undefined/optional/Date at ANY depth still require the lossless codec.
function jsonBatchType(t) {
  if(t.type==='date' || t.type==='undefined' || t.type==='optional') return false;
  if(t.type==='nullable') return jsonBatchType(t.of);
  if(t.type==='array') return jsonBatchType(t.items);
  if(t.type==='object') return entries(t.fields).every(([,v])=>jsonBatchType(v));
  return true;
}
const plainBatches=!plan.workload && types.every(jsonBatchType);
const seed = plan.inputs.seed ?? plan.seed;
// Select exactly one collection. Prefer the first eligible array (DFS, sorted
// object keys); otherwise the first string. A marker overrides that default.
const collections=[];
function collect(t,path,insideArray=false) {
  if(t.type==='nullable' || t.type==='optional') return collect(t.of,path,insideArray);
  if(t.type==='array' || t.type==='string') {
    if(!insideArray && t.scale!==false) push(collections,{t,path});
    if(t.type==='array') collect(t.items,[...path,'*'],true);
  } else if(t.type==='object') for(const k of sort(keys(t.fields))) collect(t.fields[k],[...path,k],insideArray);
}
for(let i=0;i<types.length;i++) collect(types[i],[i]);
const scaled=collections.find(c=>c.t.scale===true) ?? collections.find(c=>c.t.type==='array') ?? collections[0];
const scaling={status:scaled?'scaled':'unscaled',path:scaled?.path??null,collection:scaled?.t.type??null,rule:'one collection; explicit scale:true or first array DFS, then first string; nested collections bounded'};
// Select one number/string/Date leaf as a freshness witness on unscaled
// batches. Keep wrappers on that path present; their absent/null branches
// remain covered by untimed checks. One distinct leaf makes the tuple distinct.
const freshAncestors=new SetCtor();
function markFresh(t) {
  let found=t.type==='number' || (t.type==='string' && !t.pattern) || t.type==='date';
  if(t.type==='nullable' || t.type==='optional') found=markFresh(t.of);
  else if(t.type==='array') found=markFresh(t.items);
  else if(t.type==='object') {
    for(const k of sort(keys(t.fields))) if(markFresh(t.fields[k])) {found=true;break;}
  }
  if(found) setAdd(freshAncestors,t);
  return found;
}
scaling.memo_sensitive=!scaled && !types.some(markFresh);
scaling.correctness_nested_array_lengths=[9,17,64];
const coveragePlans=[];
const uniqueRecords=new Map();
scaling.unique_arrays=[];
let recordUniqueProbes=false;
function cover(t,path=[]) {
  if(t.type==='enum') for(const value of t.values) push(coveragePlans,{enum:t,value});
  if(t.type==='string') {
    for(const sample of t.samples || []) push(coveragePlans,{string:t,sample});
    if(t.pattern!==undefined) for(let branch=0;branch<plan.patterns[t.pattern].length;branch++) push(coveragePlans,{pattern:t,branch});
  }
  if(t.type==='nullable' || t.type==='optional') {
    for(const branch of t.type==='nullable'?['null']:['missing','undefined']) push(coveragePlans,{wrapper:t,branch});
    cover(t.of,path);
  } else if(t.type==='array') {
    if(t.unique_by?.length) {
      push(coveragePlans,{array:t,length:4093});
      const record={path,requested_actual:[],observations:'initial correctness and size probes',note:'requested sizes are upper bounds; finite key domains may shorten arrays'};
      uniqueRecords.set(t,record);push(scaling.unique_arrays,record);
    }
    if(t!==scaled?.t) for(const length of [9,17,64]) push(coveragePlans,{array:t,length});
    cover(t.items,[...path,'*']);
  } else if(t.type==='object') for(const k of sort(keys(t.fields))) cover(t.fields[k],[...path,k]);
}
for(let i=0;i<types.length;i++) cover(types[i],[i]);
const scaleAncestors=new SetCtor();
function markScale(t) {
  let found=t===scaled?.t;
  if(t.type==='nullable' || t.type==='optional') found=markScale(t.of)||found;
  else if(t.type==='array') found=markScale(t.items)||found;
  else if(t.type==='object') for(const k of keys(t.fields)) found=markScale(t.fields[k])||found;
  if(found) setAdd(scaleAncestors,t);
  return found;
}
for(const t of types) markScale(t);
const fieldPlans=new Map();
function fieldsFor(t) {
  if(!fieldPlans.has(t)) fieldPlans.set(t,arrayMap(sort(keys(t.fields)),k=>[k,t.fields[k]]));
  return fieldPlans.get(t);
}

function random(index) { let x=(seed ^ imul(index+1,2654435761))>>>0; x^=x<<13;x^=x>>>17;x^=x<<5;return x>>>0; }
function position(index,part) { return (imul(index+1,31)+part+17)>>>0; }
function fieldIndex(index,key) { let h=index;for(let i=0;i<key.length;i++) h=position(h,charCodeAt(key,i));return h; }
const OMIT=Symbol('omitted field');
function wrapperIndex(index) { return random(position(index,0x4f1bbc)); }
let finiteBase=0;
const finiteOrdinals=new Map();
function nextFinite(t) {
  const ordinal=finiteOrdinals.get(t)??finiteBase;
  finiteOrdinals.set(t,(ordinal+1)>>>0);
  return ordinal;
}
function generatedArgs(index,size,edge,benchmark=false,coverage=null,ordinal=index) {
  finiteBase=ordinal>>>0;finiteOrdinals.clear();
  return arrayMap(types,(t,p)=>generate(t,position(index,p),size,edge,benchmark,coverage));
}
function patternString(t,index,size,edge,forcedBranch=null) {
  const branches=plan.patterns[t.pattern],branch=branches[(forcedBranch??index)%branches.length];
  let out='';
  for(let i=0;i<branch.length;i++) {
    const atom=branch[i],r=random(position(index,i));
    const cap=min(atom.max,max(atom.min,size));
    const n=edge?(index%2?atom.max:atom.min):atom.min+r%(cap-atom.min+1);
    for(let j=0;j<n;j++) out+=atom.chars[random(position(r,j))%atom.chars.length];
  }
  return out;
}
function generate(t,index,size,edge,benchmark=false,coverage=null) {
  const target=scaled && t===scaled.t;
  const present=coverage || (benchmark && (setHas(scaleAncestors,t) || setHas(freshAncestors,t)));
  switch(t.type) {
    case 'nullable':
      if(coverage?.wrapper===t && coverage.branch==='null') return null;
      return !present && index%4===0 ? null : generate(t.of,wrapperIndex(index),size,edge,benchmark,coverage);
    case 'optional':
      if(coverage?.wrapper===t) return coverage.branch==='missing'?OMIT:undefined;
      if(!present && index%4===0) return OMIT;
      return !present && index%4===1 ? undefined : generate(t.of,wrapperIndex(index),size,edge,benchmark,coverage);
    case 'number': {
      const edges=numberDomains[t.domain];
      if(edge) return edges[index%edges.length];
      if(coverage) return 1+random(index)%17; // Avoid cancellation hiding skipped array tails.
      // random is a permutation of 32-bit indexes. Do not reduce unscaled
      // benchmark values modulo size: that created artificial memo hits.
      if(benchmark && !scaled) {const value=random(index)-2147483648;return t.domain==='integer'?value:value/8;}
      const value=(random(index)%max(3,size*2))-size;
      return t.domain==='integer'?value:index%4===0?value/8:index%4===1?value+0.5:value;
    }
    case 'string': {
      if(coverage?.string===t) return coverage.sample;
      // Samples supplement, never replace, unconstrained default edges.
      if(edge && t.pattern===undefined) return stringEdges[index%stringEdges.length];
      const samples=t.samples || [],ordinal=nextFinite(t);
      if(coverage?.pattern===t) return patternString(t,ordinal,target?size:4,edge,coverage.branch);
      if(!edge && samples.length && ordinal%(samples.length+1)<samples.length) return samples[ordinal%(samples.length+1)];
      if(t.pattern!==undefined) return patternString(t,ordinal,target?size:4,edge);
      const length=target?size:4;
      return edge?stringEdges[index%stringEdges.length]:repeat(index%3===0?'e\u0301':index%3===1?'😀':'שלום',length)+S(random(index));
    }
    case 'enum': return coverage?.enum===t?coverage.value:t.values[nextFinite(t)%t.values.length];
    case 'boolean': return !!(index%2);
    case 'null': return null;
    case 'undefined': return undefined;
    case 'date': return new D(benchmark && !scaled?946684800000+random(index):dateEdges[index%dateEdges.length]);
    case 'array': {
      // Correctness-only expansion tests one node at a time; other arrays
      // stay length two, avoiding multiplicative growth through ancestors.
      const length=coverage?(coverage.array===t?coverage.length:2):edge?min(target?12:8,[0,1,2,5,11,3,8,4,6,7,12][index%11]):target?size:4;
      if(!t.unique_by?.length) return from({length},(_,j)=>generate(t.items,edge&&index%3===0?index:position(index,j),size,edge,benchmark,coverage));
      const out=[],seen=new SetCtor();
      let attempt=0;
      for(let j=0;j<length;j++) {
        let added=false;
        for(let retry=0;retry<64;retry++) {
          const value=generate(t.items,position(index,attempt++),size,edge,benchmark,coverage);
          const key=stringify(arrayMap(t.unique_by,k=>canonical(value[k])));
          if(!setHas(seen,key)) {setAdd(seen,key);push(out,value);added=true;break;}
        }
        if(!added) break; // Finite/exhausted key domains never introduce duplicates.
      }
      if(recordUniqueProbes) {
        const record=uniqueRecords.get(t);
        if(record.requested_actual.length<64 && !record.requested_actual.some(r=>r.requested===length && r.actual===out.length)) push(record.requested_actual,{requested:length,actual:out.length});
      }
      return out;
    }
    case 'object': {
      const fields=[];
      for(const [k,v] of fieldsFor(t)) {
        const value=generate(v,fieldIndex(index,k),size,edge,benchmark,coverage);
        if(value!==OMIT) push(fields,[k,value]);
      }
      return fromEntries(fields);
    }
    default: throw new E('unknown type');
  }
}
// Private pre-call anchors distinguish replacement by equal-looking copies.
// Mock spies are the only admitted function arguments; their slots are trusted.
function inputIdentities(args) {
  const graph={ids:new WeakMapCtor(),next:0,visited:null,mocks:new WeakMapCtor(),mockPrototypes:new WeakMapCtor()};
  for(let i=0;i<plan.mocks.length;i++) {
    const fn=descriptor(args,S(args.length-plan.mocks.length+i)).value;
    weakSet(graph.mocks,fn,i);weakSet(graph.mockPrototypes,fn,getProto(fn));
  }
  function visit(v) {
    if(v===null || (typeof v!=='object' && typeof v!=='function') || weakHas(graph.ids,v)) return;
    weakSet(graph.ids,v,graph.next++);
    for(const key of ownNames(v)) {
      const d=descriptor(v,key);
      if(!hasOwn(d,'value')) throw new E('accessor inputs are not supported');
      visit(d.value);
    }
  }
  visit(args);return graph;
}
function graphId(v,graph) {
  if(!weakHas(graph.ids,v)) weakSet(graph.ids,v,graph.next++);
  return weakGet(graph.ids,v);
}
// Stream an unambiguous tagged JSON graph, not a second input-sized tree.
// Flush whole tokens so UTF-16 surrogate pairs never straddle hash updates.
function argumentHash(args,graph) {
  const hash=createHash('sha256'),active=new SetCtor();let chunk='';
  function write(text) {chunk+=text;if(chunk.length>=32768) {hashUpdate(hash,chunk);chunk='';}}
  function visit(v) {
    if(v===undefined) {write('["undefined"]');return;}
    if(v===null) {write('["null"]');return;}
    const type=typeof v;
    if(type==='boolean') {write(v?'["boolean","true"]':'["boolean","false"]');return;}
    if(type==='number') {write('["number","'+(isNaN(v)?'NaN':is(v,-0)?'-0':S(v))+'"]');return;}
    if(type==='string') {write('["string:utf16le","'+bufferString(bufferFrom(v,'utf16le'),'hex')+'"]');return;}
    if(type==='bigint') {write('["bigint","'+S(v)+'"]');return;}
    if(type!=='object' && type!=='function') throw new E('unsupported argument: '+type);
    if(isProxy(v)) throw new E('proxy arguments are not supported');
    if(symbols(v).length) throw new E('symbol argument keys are not supported');
    if(setHas(active,v)) throw new E('cyclic arguments are not supported');
    const id=graphId(v,graph);
    if(setHas(graph.visited,v)) {write('["ref",'+id+']');return;}
    setAdd(graph.visited,v);setAdd(active,v);
    let shape,epoch,date=false;
    const proto=getProto(v);
    if(typeof v==='function') {
      if(!weakHas(graph.mocks,v) || proto!==weakGet(graph.mockPrototypes,v)) throw new E('only owned mock function arguments are supported');
      shape='mock';
    } else {
      if(proto===realmDatePrototype || proto===hostDatePrototype) {
        epoch=dateTime(v);date=true;shape='date';
      } else if(isArray(v)) {
        if(proto!==realmArrayPrototype && proto!==hostArrayPrototype) throw new E('unsupported argument prototype');
        shape='array';
      } else {
        if(objectTag(v)!=='[object Object]' || (proto!==null && proto!==hostObjectPrototype && proto!==realmObjectPrototype)) throw new E('only plain object arguments are supported');
        shape=proto===null?'object:null':'object';
      }
    }
    write('['+stringify(shape)+','+id+','+(extensible(v)?'true':'false')+',');
    if(date) {write(stringify(canonical(epoch)));write(',');}
    if(shape==='mock') {write(S(weakGet(graph.mocks,v)));write(',');}
    write('[');
    const names=ownNames(v);
    for(let i=0;i<names.length;i++) {
      const key=names[i],d=descriptor(v,key);
      if(!hasOwn(d,'value')) throw new E('accessor arguments are not supported');
      const flags=(d.enumerable?1:0)+(d.configurable?2:0)+(d.writable?4:0);
      if(i) write(',');
      write('['+stringify(key)+','+flags+',');visit(d.value);write(']');
    }
    write(']]');setDelete(active,v);
  }
  visit(args);if(chunk.length) hashUpdate(hash,chunk);return hashDigest(hash,'hex');
}
function canonical(v,seen=new SetCtor(),graph=null) {
  if(v === undefined) return ['undefined'];
  if(v === null) return ['null'];
  if(typeof v === 'number') return ['number',isNaN(v)?'NaN':is(v,-0)?'-0':S(v)];
  if(typeof v === 'string') return ['string:utf16le',bufferString(bufferFrom(v,'utf16le'),'hex')];
  if(typeof v === 'boolean' || typeof v === 'bigint') return [typeof v,S(v)];
  if(typeof v !== 'object') throw new E('unsupported output: '+typeof v);
  if(graph && isProxy(v)) throw new E('proxy outputs are not supported');
  if(setHas(seen,v)) throw new E('cyclic output is not supported');
  const id=graph?graphId(v,graph):null;
  if(graph && setHas(graph.visited,v)) return ['ref',id];
  if(graph) setAdd(graph.visited,v);
  setAdd(seen,v);
  let result, epoch, date=false;
  try { epoch=dateTime(v);date=true; } catch(_) {}
  if(date) result=['date',canonical(epoch)];
  else if(isArray(v)) result=['array',from({length:v.length},(_,i)=> {
    const d=descriptor(v,S(i));
    if(!d) return ['hole'];
    if(!hasOwn(d,'value')) throw new E('accessor outputs are not supported');
    return canonical(d.value,seen,graph);
  })];
  else {
    const proto=getProto(v);
    if(objectTag(v)!=='[object Object]' || (proto!==null && proto!==hostObjectPrototype && proto!==realmObjectPrototype)) throw new E('only plain objects, arrays and Date outputs are supported');
    if(symbols(v).length) throw new E('symbol keys are not supported');
    result=['object',arrayMap(sort(keys(v)), k=> {
      const d=descriptor(v,k);
      if(!hasOwn(d,'value')) throw new E('accessor outputs are not supported');
      return [canonical(k),canonical(d.value,seen,graph)];
    })];
  }
  if(graph) push(result,id);
  setDelete(seen,v);return result;
}
const encodedMocks = stringify(arrayMap(plan.mocks,m=>({...m,delay_ms:m.batch_of ? plan.mocks.find(x=>x.name===m.batch_of).delay_ms : m.delay_ms,returns:canonical(m.batch_of ? plan.mocks.find(x=>x.name===m.batch_of).returns : m.returns)})));
function encodeInput(args) {
  return stringify(args,function(k,v) {
    const original=this[k];
    if(original!==null && typeof original==='object' && objectTag(original)==='[object Date]') return '\u0000d'+S(dateTime(original));
    if(typeof v==='string') return stringSlice(v,0,1)==='\u0000'?'\u0000s'+v:v;
    if(v===undefined) return '\u0000u';
    if(typeof v==='number' && (!finite(v) || is(v,-0))) return '\u0000n'+(is(v,-0)?'-0':S(v));
    return v;
  });
}
function makeInput(args,plain=false) {const token=++sequence;const values=api.args(plain?stringify(args):encodeInput(args),encodedMocks,token,plain);return {token,args:values,graph:inputIdentities(values)};}
async function invoke(args, preparedInput) {
  const input=preparedInput ?? makeInput(args);
  const run={token:input.token,args:input.args,graph:input.graph,calls:[],completed:false};
  const done=new PromiseCtor(resolve=>{run.resolve=resolve;});
  current=run;run.start=clock();
  api.invoke(fn,input.args,run.token);
  await done;
  // A host turn drains nested realm microtasks before any outcome snapshot.
  // This is outside run.ns; the existing parent deadline bounds endless queues.
  await new PromiseCtor(resolve=>hostSetImmediate(resolve));
  if(keys(timers).length) { violation='background timer survived function return'; }
  return run;
}
let unresolvedName = false;
function outcome(run) {
  const graph=run.graph;graph.visited=new SetCtor();
  const args=argumentHash(run.args,graph);
  let result;
  if(run.kind==='throw'||run.kind==='reject') {
    const errorClass=S(run.value?.constructor?.name ?? typeof run.value);
    unresolvedName ||= errorClass==='ReferenceError';
    result=[run.kind,canonical(errorClass),canonical(S(run.value?.message ?? run.value))];
  } else result=[run.kind,canonical(run.value,new SetCtor(),graph)];
  const value={result,arguments:args,calls:arraySlice(run.calls)};current=null;return value;
}
function outcomeHash(value) {return {outcome:digest([value.result,value.calls]),arguments:value.arguments};}
function resultHash(value) {
  // Number identities from the returned graph only, not from the arguments.
  const graph={ids:new WeakMapCtor(),next:0,visited:new SetCtor()};
  return digest(canonical(value,new SetCtor(),graph));
}
let diagnosticName=null, diagnosticLeaves=[];
function readable(t) {
  if(t[0]==='string:utf16le') return stringify(bufferString(bufferFrom(t[1],'hex'),'utf16le'));
  if(t[0]==='number' || t[0]==='boolean' || t[0]==='bigint') return t[1];
  if(t[0]==='null') return 'null';
  if(t[0]==='array') return '[array length '+t[1].length+']';
  if(t[0]==='object') return '{object}';
  if(t[0]==='date') return 'Date('+readable(t[1])+')';
  if(t[0]==='ref') return 'reference #'+S(t[1]);
  return t[0];
}
function leaves(t,path,out) {
  if(t[2]!==undefined && ['array','object','date'].includes(t[0])) push(out,{path:path+'.<identity>',value:S(t[2])});
  if(t[0]==='array') {
    push(out,{path,value:'<array>'});
    push(out,{path:path+'.length',value:S(t[1].length)});
    for(let i=0;i<t[1].length;i++) leaves(t[1][i],path+'['+i+']',out);
  } else if(t[0]==='object') {
    push(out,{path,value:'<object>'});
    for(const pair of t[1]) {
      const key=bufferString(bufferFrom(pair[0][1],'hex'),'utf16le');
      const p=/^[A-Za-z_$][A-Za-z0-9_$]*$/.test(key)?path+'.'+key:path+'['+stringify(key)+']';
      push(out,{path:p,value:'<present>'}); leaves(pair[1],p,out);
    }
    push(out,{path,value:'<end object>'});
  } else push(out,{path,value:stringSlice(readable(t),0,200),hash:digest(t)});
}
let checkSnapshots=null;
function checked(name,run) {
  if(run===null) return {name,kind:'skipped',hash:outcomeHash({result:null,calls:[],arguments:digest(null)}),preview:"skipped diagnostic",detail:null};
  const value=outcome(run);
  if(checkSnapshots) {
    push(checkSnapshots,{name,args:run.args,graph:run.graph,hash:value.arguments,size_index:currentSizeIndex});
    run.graph.visited=null; // Do not retain return-only nodes through the quiet period.
  }
  const text=stringify(value);
  const detail=diagnosticName===name || text.length<=4096;
  if(detail) {
    diagnosticLeaves=[];
    push(diagnosticLeaves,{path:'$.outcome',value:value.result[0]});
    leaves(value.result[1],'$',diagnosticLeaves);
    push(diagnosticLeaves,{path:'$.arguments',hash:value.arguments,value:value.arguments});
    if(value.result.length>2) leaves(value.result[2],'$.error',diagnosticLeaves);
    for(let i=0;i<value.calls.length;i++) {
      push(diagnosticLeaves,{path:'$.calls['+i+'].name',value:stringify(value.calls[i][0])});
      leaves(value.calls[i][1],'$.calls['+i+'].args',diagnosticLeaves);
    }
    push(diagnosticLeaves,{path:'$.calls.length',value:S(value.calls.length)});
  }
  return {name,kind:run.kind,hash:outcomeHash(value),preview:stringSlice(readable(value.result[1]),0,160),detail:detail && !diagnosticName ? diagnosticLeaves : null};
}
let activeRequest=null;
let currentCase=null,currentSizeIndex=null;
async function diagnosticInvoke(args) { if(diagnosticName && currentCase!==diagnosticName) return null; return invoke(args); }
function progress(name,size_index=null) {currentCase=name;currentSizeIndex=size_index;reply({nonce:activeRequest.nonce,op:'progress',case:name,size_index});}
async function quietArguments(snapshots) {
  // A finite end-of-phase quiet period supplements primitive refusal. It does
  // not extend any request deadline and is never inside an invocation clock.
  await new PromiseCtor(resolve=>hostSetTimeout(resolve,75));
  await new PromiseCtor(resolve=>hostSetImmediate(resolve));
  for(const snapshot of snapshots) {
    progress(snapshot.name,snapshot.size_index);
    let actual;
    snapshot.graph.visited=new SetCtor();
    try {actual=argumentHash(snapshot.args,snapshot.graph);}
    catch(error) {throw new E('mutates its arguments differently after call: '+snapshot.name+'; '+error.message);}
    finally {snapshot.graph.visited=null;}
    if(actual!==snapshot.hash) throw new E('mutates its arguments differently after call: '+snapshot.name);
  }
}
async function loadEntry() {
  if(!fn) fn=plan.module_context?.module?await moduleEntry():runScript(script,context,{timeout:500});
  if(typeof fn !== 'function') throw new E('entry must be a function');
}
async function check() {
  checkSnapshots=[];
  try {
    recordUniqueProbes=true;
    await loadEntry();
    const checks=[];
    const zones=['UTC','America/New_York'];
    let resultCases=null;
    if(!diagnosticName && plan.inputs.must_differ?.length) {
      resultCases=new SetCtor();
      for(const pair of plan.inputs.must_differ) {
        setAdd(resultCases,pair[0]);setAdd(resultCases,pair[1]);
      }
    }
    for(let zone=0;zone<zones.length;zone++) {
      const tz=zones[zone];environment.TZ=tz;
      for(let i=0;i<plan.inputs.cases.length;i++) {
        const name=`${tz}:explicit:${i}`;
        progress(name);
        const run=await diagnosticInvoke(plan.inputs.cases[i].args);
        const row=checked(name,run);
        if(resultCases && setHas(resultCases,i) && (row.kind==='return' || row.kind==='resolve')) {
          row.result_hash=resultHash(run.value);
        }
        push(checks,row);
      }
      if(!plan.workload && types.length) for(let i=0;i<33;i++) {progress(`${tz}:edge:${i}`);push(checks,checked(`${tz}:edge:${i}`,await diagnosticInvoke(generatedArgs(i,12,true))));}
      if(!plan.workload && types.length) for(let i=0;i<16;i++) {progress(`${tz}:seeded:${i}`);push(checks,checked(`${tz}:seeded:${i}`,await diagnosticInvoke(generatedArgs(random(i)%10000,1+random(i+16)%16,false,false,null,i))));}
      for(let i=0;!plan.workload && i<coveragePlans.length;i++) {
        const c=coveragePlans[i],name=`${tz}:${c.array?'nested-array':c.string?'sample':c.enum?'enum':c.pattern?'pattern':'wrapper'}:${i}:${c.length??c.branch??'literal'}`;
        progress(name);
        push(checks,checked(name,await diagnosticInvoke(generatedArgs(i,4,false,false,c))));
      }
    }
    environment.TZ='UTC';
    for(let i=0;i<plan.sizes.length;i++) {progress(`size:${plan.sizes[i]}`,i);push(checks,checked(`size:${plan.sizes[i]}`,await diagnosticInvoke(batchArgs(i,0,0))));}
    recordUniqueProbes=false;
    await quietArguments(checkSnapshots);
    return {checks,input_types:types,scaling};
  } finally {checkSnapshots=null;recordUniqueProbes=false;}
}
// Different deterministic content per batch AND per call, identical across
// workers. No retained-input cache hits at the three-size benchmark boundary.
function batchArgs(index,batch,call) {
  if(plan.workload) return plan.inputs.cases[(batch+call)%plan.inputs.cases.length].args;
  // Coprime strides are collision-free over 30 rounds x 65536 calls before
  // the invertible per-position/per-field 32-bit mapping (range < 2^32).
  const derived=imul(batch+1,104729)+imul(call+1,7919)+19;
  return types.length?generatedArgs(derived,plan.sizes[index],false,true,null,batch+call):(plan.inputs.cases[0]?.args??[]);
}
let prepared=null, pending=null;
async function dispatch(request) {
  activeRequest=request;
  let result;
  if(request.op==='diagnose') {
    diagnosticName=request.name;
    if(request.name.startsWith('timed:')) {
      const parts=request.name.split(':'); environment.TZ='UTC';
      await loadEntry();
      checked(request.name,await invoke(null,makeInput(batchArgs(N(parts[1]),N(parts[2]),N(parts[3])),plainBatches)));
    } else await check();
    diagnosticName=null; result={length:diagnosticLeaves.length};
  }
  else if(request.op==='inspect') {
    result={hash:digest(arraySlice(diagnosticLeaves,0,request.prefix)),leaf:diagnosticLeaves[request.leaf]??null};
  }
  else if(request.op==='check') result=await check();
  else if(request.op==='prepare') {prepared={index:request.index,batch:request.batch,next:0,inputs:from({length:request.count},(_,i)=>makeInput(batchArgs(request.index,request.batch,i),plainBatches))};result={prepared:true};}
  else if(request.op==='oracle') {
    const hashes=[];
    for(let i=0;i<request.count;i++) push(hashes,outcomeHash(outcome(await invoke(null,makeInput(batchArgs(request.index,request.batch,i),plainBatches)))));
    result={hashes};
  } else if(request.op==='sample') {
    if(!prepared || prepared.next!==0) throw new E('sample not prepared');
    const started=clock(),hashes=[];let ns=0n;
    for(let i=0;i<prepared.inputs.length;i++) {
      const run=await invoke(null,prepared.inputs[i]);ns+=run.ns;
      push(hashes,outcomeHash(outcome(run))); // Outside each call's clock, before the next call.
    }
    result={us:N(ns)/1000/prepared.inputs.length,total_us:N(clock()-started)/1000,hashes};prepared=null;
  } else if(request.op==='call') {
    if(!prepared || prepared.next!==request.call || pending) throw new E('invalid call order');
    pending=await invoke(null,prepared.inputs[request.call]);
    // Input preparation must not be in the Rust wall-clock timing request.
    result={us:N(pending.ns)/1000};
  } else if(request.op==='result') {
    if(!pending || !prepared || prepared.next!==request.call) throw new E('invalid result order');
    result={hash:outcomeHash(outcome(pending))};pending=null;prepared.next++;
  } else throw new E('unknown request');
  return {...result,nonce:request.nonce,op:request.op,violation,unresolved_name:unresolvedName};
}
const reader=createInterface({input:process.stdin,crlfDelay:Infinity});
let tail=promiseResolve();
on(reader,'line',line=> {
  let request;
  try {request=parse(line);} catch(_) {reply({error:'invalid request'});return;}
  tail=promiseThen(tail,async()=> {
    try {reply(await dispatch(request));}
    catch(error) {reply({nonce:request.nonce,op:request.op,error:`${error.name}: ${error.message}`,violation,unresolved_name:unresolvedName});}
  });
});
