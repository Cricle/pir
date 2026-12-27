// Dependency-free syntax highlighter.
//
// The PWA has no bundler and vendors no highlighter, so this module implements
// a small lexer for the languages that actually show up in agent transcripts.
// It is escape-first (every emitted chunk goes through escapeHtml) and falls
// back to plain escaped text for unknown languages.

import { escapeHtml } from "./formatters.js";

const JS_KEYWORDS = new Set([
  "async", "await", "break", "case", "catch", "class", "const", "continue",
  "debugger", "default", "delete", "do", "else", "export", "extends", "false",
  "finally", "for", "from", "function", "get", "if", "import", "in",
  "instanceof", "let", "new", "null", "of", "return", "set", "static",
  "super", "switch", "this", "throw", "true", "try", "typeof", "undefined",
  "var", "void", "while", "with", "yield",
]);
const JS_TYPES = new Set([
  "Promise", "Array", "Object", "String", "Number", "Boolean", "Map", "Set",
  "Date", "RegExp", "Error", "JSON", "Math", "console", "document", "window",
  "globalThis",
]);
const RUST_KEYWORDS = new Set([
  "as", "async", "await", "break", "const", "continue", "crate", "dyn",
  "else", "enum", "extern", "false", "fn", "for", "if", "impl", "in", "let",
  "loop", "match", "mod", "move", "mut", "pub", "ref", "return", "self",
  "Self", "static", "struct", "super", "trait", "true", "type", "unsafe",
  "use", "where", "while",
]);
const RUST_TYPES = new Set([
  "String", "str", "Vec", "Option", "Result", "Box", "Arc", "Rc", "HashMap",
  "HashSet", "BTreeMap", "usize", "isize", "u8", "u16", "u32", "u64", "u128",
  "i8", "i16", "i32", "i64", "i128", "f32", "f64", "bool", "char", "Some",
  "None", "Ok", "Err", "Self",
]);
const PY_KEYWORDS = new Set([
  "and", "as", "assert", "async", "await", "break", "class", "continue",
  "def", "del", "elif", "else", "except", "False", "finally", "for", "from",
  "global", "if", "import", "in", "is", "lambda", "None", "nonlocal", "not",
  "or", "pass", "raise", "return", "True", "try", "while", "with", "yield",
]);
const PY_TYPES = new Set([
  "str", "int", "float", "bool", "list", "dict", "set", "tuple", "bytes",
  "print", "len", "range", "enumerate", "zip", "open", "isinstance", "type",
]);
const GO_KEYWORDS = new Set([
  "break", "case", "chan", "const", "continue", "default", "defer", "else",
  "fallthrough", "for", "func", "go", "goto", "if", "import", "interface",
  "map", "package", "range", "return", "select", "struct", "switch", "type",
  "var", "nil", "true", "false",
]);
const GO_TYPES = new Set([
  "string", "int", "int64", "uint", "byte", "rune", "bool", "error", "float64",
  "fmt", "make", "append", "len", "cap", "new",
]);
const BASH_KEYWORDS = new Set([
  "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done",
  "case", "esac", "function", "in", "select", "time", "return", "exit",
  "export", "local", "readonly", "declare", "set", "unset", "true", "false",
]);
const BASH_BUILTINS = new Set([
  "echo", "cd", "pwd", "ls", "cat", "grep", "sed", "awk", "find", "curl",
  "git", "cargo", "npm", "node", "python", "make", "printf", "test", "source",
  "which", "xargs", "sort", "head", "tail", "wc", "mkdir", "rm", "cp", "mv",
]);
const SQL_KEYWORDS = new Set([
  "select", "from", "where", "and", "or", "not", "null", "insert", "into",
  "values", "update", "set", "delete", "create", "table", "drop", "alter",
  "join", "left", "right", "inner", "outer", "on", "group", "by", "order",
  "having", "limit", "offset", "as", "distinct", "case", "when", "then",
  "else", "end", "union", "all", "primary", "key", "foreign", "references",
  "index", "default", "asc", "desc", "between", "like", "in", "exists",
]);

const LANGUAGE_FAMILIES = {
  js: "js", javascript: "js", mjs: "js", cjs: "js", jsx: "js",
  ts: "js", typescript: "js", tsx: "js",
  rust: "rust", rs: "rust",
  python: "python", py: "python",
  go: "go", golang: "go",
  bash: "bash", sh: "bash", shell: "bash", zsh: "bash", console: "bash",
  json: "json", jsonc: "json",
  html: "html", xml: "html", svg: "html", vue: "html",
  css: "css", scss: "css", less: "css",
  yaml: "yaml", yml: "yaml", toml: "toml", ini: "toml",
  sql: "sql",
  diff: "diff", patch: "diff",
  c: "c", h: "c", cc: "c", cpp: "c", cxx: "c", hpp: "c", "c++": "c",
  "c#": "c", csharp: "c", cs: "c", java: "c", kotlin: "c", kt: "c",
  swift: "c", header: "c", php: "c",
};

export function languageFamily(lang = "") {
  const key = String(lang).trim().toLowerCase().replace(/^language-/, "");
  return LANGUAGE_FAMILIES[key] || "";
}

function span(kind, text) {
  return `<span class="tok-${kind}">${escapeHtml(text)}</span>`;
}

const IDENT_START = /[A-Za-z_$]/;
const IDENT_REST = /[A-Za-z0-9_$]/;

function scanString(code, start, quote) {
  let i = start + 1;
  while (i < code.length) {
    const ch = code[i];
    if (ch === "\\") {
      i += 2;
      continue;
    }
    if (ch === quote) return i + 1;
    if (ch === "\n" && quote !== "`") return i;
    i += 1;
  }
  return i;
}

function highlightGeneric(code, family) {
  const config = {
    js: { line: ["//"], block: ["/*", "*/"], quotes: "\"'`", keywords: JS_KEYWORDS, types: JS_TYPES },
    rust: { line: ["//"], block: ["/*", "*/"], quotes: "\"'", keywords: RUST_KEYWORDS, types: RUST_TYPES },
    python: { line: ["#"], block: [], quotes: "\"'", keywords: PY_KEYWORDS, types: PY_TYPES },
    go: { line: ["//"], block: ["/*", "*/"], quotes: "\"'`", keywords: GO_KEYWORDS, types: GO_TYPES },
    bash: { line: ["#"], block: [], quotes: "\"'", keywords: BASH_KEYWORDS, types: BASH_BUILTINS },
    c: { line: ["//"], block: ["/*", "*/"], quotes: "\"'", keywords: JS_KEYWORDS, types: new Set() },
    sql: { line: ["--"], block: ["/*", "*/"], quotes: "'\"", keywords: SQL_KEYWORDS, types: new Set(), caseInsensitive: true },
    yaml: { line: ["#"], block: [], quotes: "\"'", keywords: new Set(["true", "false", "null", "yes", "no"]), types: new Set() },
    toml: { line: ["#"], block: [], quotes: "\"'", keywords: new Set(["true", "false"]), types: new Set() },
  }[family] || { line: [], block: [], quotes: "\"'", keywords: new Set(), types: new Set() };

  const out = [];
  let i = 0;
  let atLineStart = true;

  while (i < code.length) {
    const ch = code[i];

    // Comments.
    if (config.line.some((prefix) => code.startsWith(prefix, i))) {
      let end = code.indexOf("\n", i);
      if (end === -1) end = code.length;
      out.push(span("comment", code.slice(i, end)));
      i = end;
      continue;
    }
    if (config.block.length && code.startsWith(config.block[0], i)) {
      let end = code.indexOf(config.block[1], i + config.block[0].length);
      end = end === -1 ? code.length : end + config.block[1].length;
      out.push(span("comment", code.slice(i, end)));
      i = end;
      continue;
    }

    // Strings.
    if (config.quotes.includes(ch)) {
      const end = scanString(code, i, ch);
      out.push(span("string", code.slice(i, end)));
      i = end;
      atLineStart = false;
      continue;
    }

    // Numbers.
    if (/[0-9]/.test(ch)) {
      let j = i + 1;
      while (j < code.length && /[0-9a-fA-FxX._eE+-]/.test(code[j])) {
        if ((code[j] === "-" || code[j] === "+") && !/[eE]/.test(code[j - 1])) break;
        j += 1;
      }
      out.push(span("number", code.slice(i, j)));
      i = j;
      continue;
    }

    // Identifiers / keywords / calls.
    if (IDENT_START.test(ch)) {
      let j = i + 1;
      while (j < code.length && IDENT_REST.test(code[j])) j += 1;
      const word = code.slice(i, j);
      const probe = config.caseInsensitive ? word.toLowerCase() : word;
      const rest = code.slice(j).trimStart();
      if (config.keywords.has(probe)) out.push(span("keyword", word));
      else if (config.types.has(probe)) out.push(span("type", word));
      else if (rest.startsWith("(")) out.push(span("function", word));
      else out.push(escapeHtml(word));
      i = j;
      atLineStart = false;
      continue;
    }

    // Operators / punctuation.
    if (/[+\-*/%=<>!&|^~?:.,;()[\]{}]/.test(ch)) {
      let j = i + 1;
      while (j < code.length && /[+\-*/%=<>!&|^~?:&]/.test(code[j]) && j - i < 3) j += 1;
      out.push(span("punct", code.slice(i, j)));
      i = j;
      atLineStart = false;
      continue;
    }

    if (ch === "\n") atLineStart = true;
    out.push(escapeHtml(ch));
    i += 1;
  }

  return out.join("");
}

function highlightJson(code) {
  const out = [];
  let i = 0;
  while (i < code.length) {
    const ch = code[i];
    if (ch === '"') {
      const end = scanString(code, i, '"');
      const text = code.slice(i, end);
      const rest = code.slice(end).trimStart();
      out.push(span(rest.startsWith(":") ? "prop" : "string", text));
      i = end;
      continue;
    }
    if (/[0-9-]/.test(ch)) {
      let j = i + 1;
      while (j < code.length && /[0-9.eE+-]/.test(code[j])) j += 1;
      out.push(span("number", code.slice(i, j)));
      i = j;
      continue;
    }
    if (/^(true|false|null)\b/.test(code.slice(i))) {
      const word = code.slice(i).match(/^(true|false|null)/)[0];
      out.push(span("keyword", word));
      i += word.length;
      continue;
    }
    out.push(escapeHtml(ch));
    i += 1;
  }
  return out.join("");
}

function highlightTag(tag) {
  let html = '<span class="tok-punct">&lt;</span>';
  let i = 1;
  if (tag[i] === "/") {
    html += '<span class="tok-punct">/</span>';
    i += 1;
  }
  const name = tag.slice(i).match(/^[A-Za-z][-A-Za-z0-9:.]*/);
  if (name) {
    html += `<span class="tok-tag">${escapeHtml(name[0])}</span>`;
    i += name[0].length;
  }
  const rest = tag.slice(i, tag.endsWith(">") ? -1 : undefined);
  const attrRe = /([A-Za-z_:][-A-Za-z0-9_:.]*)(\s*=\s*)("[^"]*"|'[^']*')|([A-Za-z_:][-A-Za-z0-9_:.]*)/g;
  let last = 0;
  for (const match of rest.matchAll(attrRe)) {
    html += escapeHtml(rest.slice(last, match.index));
    if (match[4]) {
      html += `<span class="tok-attr">${escapeHtml(match[4])}</span>`;
    } else {
      html += `<span class="tok-attr">${escapeHtml(match[1])}</span>${escapeHtml(match[2])}<span class="tok-string">${escapeHtml(match[3])}</span>`;
    }
    last = match.index + match[0].length;
  }
  html += escapeHtml(rest.slice(last));
  if (tag.endsWith(">")) html += '<span class="tok-punct">&gt;</span>';
  return html;
}

function highlightHtml(code) {
  const out = [];
  let i = 0;
  while (i < code.length) {
    if (code.startsWith("<!--", i)) {
      let end = code.indexOf("-->", i + 4);
      end = end === -1 ? code.length : end + 3;
      out.push(span("comment", code.slice(i, end)));
      i = end;
      continue;
    }
    if (code[i] === "<") {
      const close = code.indexOf(">", i);
      const end = close === -1 ? code.length : close + 1;
      out.push(highlightTag(code.slice(i, end)));
      i = end;
      continue;
    }
    out.push(escapeHtml(code[i]));
    i += 1;
  }
  return out.join("");
}

function highlightCss(code) {
  const out = [];
  let i = 0;
  while (i < code.length) {
    if (code.startsWith("/*", i)) {
      let end = code.indexOf("*/", i + 2);
      end = end === -1 ? code.length : end + 2;
      out.push(span("comment", code.slice(i, end)));
      i = end;
      continue;
    }
    if (code[i] === '"' || code[i] === "'") {
      const end = scanString(code, i, code[i]);
      out.push(span("string", code.slice(i, end)));
      i = end;
      continue;
    }
    if (code[i] === "@") {
      const match = code.slice(i).match(/^@[-A-Za-z]+/);
      if (match) {
        out.push(span("keyword", match[0]));
        i += match[0].length;
        continue;
      }
    }
    if (code[i] === "#" && /^#[0-9a-fA-F]{3,8}\b/.test(code.slice(i))) {
      const match = code.slice(i).match(/^#[0-9a-fA-F]{3,8}/);
      out.push(span("number", match[0]));
      i += match[0].length;
      continue;
    }
    const property = code.slice(i).match(/^([-A-Za-z]+)(\s*:)/);
    if (property) {
      out.push(span("prop", property[1]) + escapeHtml(property[2]));
      i += property[0].length;
      continue;
    }
    out.push(escapeHtml(code[i]));
    i += 1;
  }
  return out.join("");
}

function highlightDiff(code) {
  return code
    .split("\n")
    .map((line) => {
      if (line.startsWith("+++") || line.startsWith("---")) {
        return `<span class="tok-meta">${escapeHtml(line)}</span>`;
      }
      if (line.startsWith("@@")) return `<span class="tok-meta">${escapeHtml(line)}</span>`;
      if (line.startsWith("+")) return `<span class="tok-added">${escapeHtml(line)}</span>`;
      if (line.startsWith("-")) return `<span class="tok-removed">${escapeHtml(line)}</span>`;
      return escapeHtml(line);
    })
    .join("\n");
}

/** Highlight `code` as `lang`, returning HTML that is safe to insert. */
export function highlightCode(code = "", lang = "") {
  const source = String(code);
  const family = languageFamily(lang);
  if (!family) return escapeHtml(source);
  if (family === "json") return highlightJson(source);
  if (family === "html") return highlightHtml(source);
  if (family === "css") return highlightCss(source);
  if (family === "diff") return highlightDiff(source);
  return highlightGeneric(source, family);
}
