// Keep the dependency-free browser parser identical to the native TypeScript source.
import fs from 'node:fs';
import ts from 'typescript';
const source = new URL('../src/lib/markdown.ts', import.meta.url);
const destination = new URL('../../swarmhub/static/hub/markdown.js', import.meta.url);
const result = ts.transpileModule(fs.readFileSync(source, 'utf8'), { compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.CommonJS } });
fs.writeFileSync(destination, '// Generated from mobile/src/lib/markdown.ts; regenerate with node mobile/scripts/build-markdown.mjs.\nconst KordletMarkdown = (() => {\nconst exports = {};\n' + result.outputText + '\nreturn exports;\n})();\nif (typeof module !== "undefined" && module.exports) module.exports = KordletMarkdown;\n');
