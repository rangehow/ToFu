/**
 * Lazy highlight.js grammars, bundled as ONE shared chunk.
 *
 * Splitting each grammar into its own dynamic entry cost ~1 KiB of module
 * wrapper per chunk and defeated gzip's cross-grammar dictionary (+10 KiB
 * total). A single chunk restores the dictionary; the first exotic code block
 * downloads it once and every later grammar registers from the module cache.
 */
import hljsC from 'highlight.js/lib/languages/c';
import hljsCpp from 'highlight.js/lib/languages/cpp';
import hljsCsharp from 'highlight.js/lib/languages/csharp';
import hljsCss from 'highlight.js/lib/languages/css';
import hljsDiff from 'highlight.js/lib/languages/diff';
import hljsGo from 'highlight.js/lib/languages/go';
import hljsGraphql from 'highlight.js/lib/languages/graphql';
import hljsIni from 'highlight.js/lib/languages/ini';
import hljsJava from 'highlight.js/lib/languages/java';
import hljsKotlin from 'highlight.js/lib/languages/kotlin';
import hljsLatex from 'highlight.js/lib/languages/latex';
import hljsLess from 'highlight.js/lib/languages/less';
import hljsLua from 'highlight.js/lib/languages/lua';
import hljsMakefile from 'highlight.js/lib/languages/makefile';
import hljsMarkdown from 'highlight.js/lib/languages/markdown';
import hljsObjectivec from 'highlight.js/lib/languages/objectivec';
import hljsPerl from 'highlight.js/lib/languages/perl';
import hljsPhp from 'highlight.js/lib/languages/php';
import hljsPhpTemplate from 'highlight.js/lib/languages/php-template';
import hljsPythonRepl from 'highlight.js/lib/languages/python-repl';
import hljsR from 'highlight.js/lib/languages/r';
import hljsRuby from 'highlight.js/lib/languages/ruby';
import hljsRust from 'highlight.js/lib/languages/rust';
import hljsScala from 'highlight.js/lib/languages/scala';
import hljsScss from 'highlight.js/lib/languages/scss';
import hljsSql from 'highlight.js/lib/languages/sql';
import hljsSwift from 'highlight.js/lib/languages/swift';
import hljsVbnet from 'highlight.js/lib/languages/vbnet';
import hljsWasm from 'highlight.js/lib/languages/wasm';
import hljsYaml from 'highlight.js/lib/languages/yaml';

export const lazyHljsGrammars = {
  c: hljsC,
  cpp: hljsCpp,
  csharp: hljsCsharp,
  css: hljsCss,
  diff: hljsDiff,
  go: hljsGo,
  graphql: hljsGraphql,
  ini: hljsIni,
  java: hljsJava,
  kotlin: hljsKotlin,
  latex: hljsLatex,
  less: hljsLess,
  lua: hljsLua,
  makefile: hljsMakefile,
  markdown: hljsMarkdown,
  objectivec: hljsObjectivec,
  patch: hljsDiff,
  perl: hljsPerl,
  php: hljsPhp,
  'php-template': hljsPhpTemplate,
  'python-repl': hljsPythonRepl,
  r: hljsR,
  ruby: hljsRuby,
  rust: hljsRust,
  scala: hljsScala,
  scss: hljsScss,
  sql: hljsSql,
  swift: hljsSwift,
  vbnet: hljsVbnet,
  wasm: hljsWasm,
  yaml: hljsYaml,
  yml: hljsYaml,
} as const;
