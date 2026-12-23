// Fails when a tracked file looks like it leaks a secret or personal data.
//
//   node scripts/privacy-scan.mjs          scan every file Git tracks
//   node scripts/privacy-scan.mjs FILE...  scan only these files
//
// Built-in checks are generic and safe to publish: private keys, tokens, e-mail addresses that
// are not placeholders or no-reply, and personal home folders. Maintainer-specific terms (a real
// name, a company, a note title) must never be written in this public file: they go in the
// environment variable PRIVACY_TERMS, comma-separated (in CI, a repository secret of that name).
// Findings print the file, line and rule, never the matched text.
import { execFileSync } from "node:child_process";
import { readFileSync, statSync } from "node:fs";
import { extname } from "node:path";

const RULES = [
  ["private key", /-----BEGIN [A-Z ]*PRIVATE KEY-----/],
  ["GitHub token", /\b(?:gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{30,})\b/],
  ["API key", /\bsk-[A-Za-z0-9_-]{20,}\b/],
  ["Google API key", /\b(?:AIza[A-Za-z0-9_-]{35}|AQ\.[A-Za-z0-9_-]{30,})/],
  [
    "personal home folder",
    /[A-Za-z]:\\{1,2}Users\\{1,2}(?!<|you\b|your\b|name\b|user\b|username\b)[\w.-]+|[A-Za-z]:\/Users\/(?!<|you\b|your\b|name\b|user\b|username\b)[\w.-]+|\/home\/(?!<|you\b|your\b|name\b|user\b|username\b|runner\b)[a-z][\w.-]+|\/Users\/(?!<|you\b|your\b|name\b|user\b|username\b)[A-Za-z][\w.-]+/,
  ],
];
const EMAIL = /[A-Za-z0-9._+-]+@(?:[A-Za-z0-9-]+\.)+[A-Za-z]{2,}/g;
const EMAIL_OK = /noreply|no-reply|@example\.|^(you|your|name|user|me)@/i;
const BINARY = new Set([".png", ".jpg", ".jpeg", ".gif", ".webp", ".ico", ".pdf", ".zip", ".woff", ".woff2", ".mp4", ".webm"]);
const SKIP = new Set(["Cargo.lock"]);

const terms = (process.env.PRIVACY_TERMS ?? "")
  .split(",")
  .map((t) => t.trim().toLowerCase())
  .filter(Boolean);

const files = process.argv.length > 2
  ? process.argv.slice(2)
  : execFileSync("git", ["ls-files", "-z"], { encoding: "utf8" }).split("\0").filter(Boolean);

let total = 0;
for (const file of files) {
  if (BINARY.has(extname(file).toLowerCase()) || SKIP.has(file)) continue;
  try {
    if (!statSync(file).isFile()) continue;
  } catch {
    continue;
  }
  const lines = readFileSync(file, "utf8").split(/\r?\n/);
  lines.forEach((line, index) => {
    const report = (rule) => {
      total += 1;
      console.log(`${file}:${index + 1}: ${rule}`);
    };
    for (const [name, pattern] of RULES) if (pattern.test(line)) report(name);
    for (const match of line.matchAll(EMAIL)) if (!EMAIL_OK.test(match[0])) report("e-mail address");
    const lowered = line.toLowerCase();
    for (const term of terms) if (lowered.includes(term)) report("private term from PRIVACY_TERMS");
  });
}
if (total) {
  console.log(`\n${total} finding(s). Remove the data or, for a placeholder, adjust the rule.`);
  process.exit(1);
}
console.log(`Privacy scan clean (${files.length} files, ${terms.length} private term(s) checked).`);
