# Relative source imports

Pure TS/JS function runs can use static imports from the original `code_file`:

```ts
// src/util.ts
export function double(x: number) { return x * 2; }
```

```ts
// src/task.ts
import { double } from './util';
export function f(xs: number[]) { return xs.map(x => double(x)); }
```

Select only the declaration on the second line. Candidates supply an inner
function declaration, not imports or a surrounding module. Every candidate uses
the original file's import context, resolved from that file's directory, not
the command's working directory or a candidate file's directory. Other same-file
declarations and enclosing receiver/class state are not synthesized.

Relative imports resolve explicit `.ts`/`.js` files, then extensionless `.ts`,
`.js`, `index.ts`, `index.js` paths, in that order. Canonical targets must remain
inside `repo`, or the nearest enclosing package/repository when `repo` is absent.
Sources are read into a sealed snapshot; executing code cannot edit those files.
This trusts the selected repository's source and explicitly allowlisted packages.
It is not a way to run an untrusted repository's initialization scripts.

Each relative file must use ESM import/export syntax and have a conservatively
pure initialization: function definitions, literal data, local/imported value
aliases and supported class definitions. Calls, global assignments, computed
property reads, inheritance other than `extends null`, effectful static fields
or blocks, and unsupported declarations are refused. Put computations inside
functions rather than module initializers. Dynamic imports, import attributes,
URL suffixes/escapes, `import.meta`, ambient loaders/globals, and cycles in the
runtime import graph are unsupported. Fully type-only imports are erased, not
loaded. TS must use erasable syntax.

Relative modules retain native ESM namespaces and live bindings in the same
isolated realm as the measured function. Relative re-exports are supported.
Package and virtual-module re-exports should instead use an ordinary import and
local export. Bare imports require exact entries in `packages` (or an existing
virtual `imports` entry). They keep the established realm-local CommonJS loading
contract; package resolution uses each importing file's directory, including
nested dependency versions. No host objects, callbacks or installed module
initializers are used during source discovery.

Limits: 64 relative files, 256 KiB per file, 8 MiB total source, 128 import
statements per file, 64 KiB original import prelude, and 128 scoped package
resolutions. The report's `packages.module_graph_hash` covers the source snapshot,
module context and package graph. Changed graphs cannot share timing-cache entries
or qualify across supplemental workloads.

## Missing packages

`snail --repo . doctor --json` checks declared dependencies/devDependencies using
metadata only. `init --code-file ... --lines ...` discovers direct runtime package
imports, checks their presence from the source directory and includes the exact
package allowlist in its scaffold. Neither check executes installed initializers.
Missing packages name both the request and its resolution directory:

```text
package helper not found (looked in: <directory>)
```

Doctor fails with exit 7; init fails with exit 6 and no scaffold output. Presence
is not a promise of runtime compatibility: native addons and unsupported package
formats are still refused by execution admission.
