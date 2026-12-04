// Dev-only generator of the Node-produced test vectors used by tests/jsfmt.rs and tests/nodeerr.rs.
// The Rust build and `cargo test` never run it; the JSON outputs are committed as test data.
//
// Regenerate (from the repository root, Node >= 22, Linux):
//   node tools/vectors/gen.mjs
// Writes tests/vectors/jsfmt.json, tests/vectors/nodeerr.json and tests/vectors/status_codes.json.
// jsfmt.json is deterministic (fixed PRNG seed). nodeerr.json depends on the Node version and on Linux (errno table).
// src/nodeerr.rs compiles tests/vectors/nodeerr.json in (include_str!), so regenerate it only deliberately.
// src/http/h1.rs compiles tests/vectors/status_codes.json (Node's `http.STATUS_CODES`) in the same way.

import { STATUS_CODES } from "node:http";
import { createServer } from "node:net";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { getSystemErrorMap } from "node:util";

const root = join(dirname(fileURLToPath(import.meta.url)), "..", "..");
const outDir = join(root, "tests", "vectors");
mkdirSync(outDir, { recursive: true });

// ---------------------------------------------------------------- jsfmt

const f64 = new Float64Array(1);
const u64 = new BigUint64Array(f64.buffer);
const bitsOf = (n) => {
  f64[0] = n;
  return u64[0].toString(16).padStart(16, "0");
};
const fromBits = (b) => {
  u64[0] = b;
  return f64[0];
};

// mulberry32-based 64-bit generator, fixed seed.
let seed = 0x6a09e667;
const rand32 = () => {
  seed = (seed + 0x6d2b79f5) | 0;
  let t = seed;
  t = Math.imul(t ^ (t >>> 15), t | 1);
  t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
  return (t ^ (t >>> 14)) >>> 0;
};
const rand64 = () => (BigInt(rand32()) << 32n) | BigInt(rand32());
const rand01 = () => Number(rand64() >> 11n) / 2 ** 53;

const values = [];
const add = (n) => values.push(n);

// Fixed list: exact ties, boundaries, magnitudes, special values.
for (const n of [
  0, -0, 1, -1, 2, 10, 100, 1000, 12345, 0.5, 1.5, 2.5, 3.5, 0.25, 0.75, 0.125, 0.375, 0.0625, 0.1875, 2.0625, 1.0625, 10.0625, 0.015625, 0.046875, 2.015625,
  1.0005, 1.0004999, 1.0015, 1.005, 1.45, 8.345, 10.235, 0.0005, 0.0015, 0.00049999, 0.0004, 0.0006, 2.5e-7, 5e-7, 1.5e-7, 1e-7, 1e-6, 1.5e-6, 9.5e-7, 123e-9, 1e-5, 0.00001, 0.000001, 0.0000001,
  1e20, 1e21, 1.5e21, 9.99e20, 999999999999999900000, 123456789012345680000, 1e22, 1e100, 1e300, 1.7976931348623157e308, 5e-324, 2.2250738585072014e-308, 1e-300,
  Number.MAX_SAFE_INTEGER, Number.MIN_SAFE_INTEGER, 2 ** 53 + 2, 2 ** 31, 2 ** 32, 2 ** 63, 2 ** 64, 4294967295, 2147483647, 2147483648,
  0.1, 0.2, 0.3, 0.1 + 0.2, 1 / 3, 2 / 3, 5 / 9, 100 / 3, 1e5 / 3, 1.1, 2.2, 3.3, 4.35, 0.07, 0.57, 1.255, 1.0049999999999999, 99.99999, 99.9995, 0.99999, 0.9995, 0.99995, 0.999995,
  1.9999999, 9.9995, 9.99995, 59.94005, 29.97, 23.976, 59.94, 30000 / 1001, 60000 / 1001, 24000 / 1001, 16.6666666667, 2.0, 2.002, 6.006, 0.033333, 0.0333333,
  NaN, Infinity, -Infinity,
]) {
  add(n);
  if (Number.isFinite(n)) add(-n);
}
// j / 2^k: exact ties for toFixed(3) (k = 4) and toFixed(5) (k = 6), near-ties for the others.
for (let j = 1; j <= 160; j++) for (const k of [4, 5, 6, 7]) add(j / 2 ** k);
// Playlist durations and frame rates.
for (let k = 0; k <= 1500; k++) {
  add(k / 90000);
  add(k / 48000);
  add(k / 1000);
  add((k * 1001) / 30000);
}
for (let k = 1; k <= 400; k++) add((k * 37) / 90000 + 1 / 3);
// Decimals with at most 6 digits.
for (let i = 0; i < 300; i++) {
  const d = 10 ** (1 + (i % 6));
  add(Math.floor(rand01() * 1e7) / d);
}
// Seeded pseudo-random values: uniform, scaled, integers, and raw bit patterns (all magnitudes).
for (let i = 0; i < 600; i++) add(rand01() * 12);
for (let i = 0; i < 300; i++) add(rand01() * 1e6);
for (let i = 0; i < 300; i++) add(Math.floor(rand01() * 2 ** (1 + (i % 70))));
for (let i = 0; i < 300; i++) add(-(rand01() * 10 ** ((i % 30) - 10)));
for (let i = 0; i < 500; i++) {
  const n = fromBits(rand64());
  add(Number.isNaN(n) ? 0.5 : n);
}

const jsonStr = (n) => JSON.stringify(n);
const cases = values.map((n) => [bitsOf(n), n.toFixed(3), n.toFixed(5), String(n), jsonStr(n)]);
writeFileSync(
  join(outDir, "jsfmt.json"),
  [
    "{",
    `"generated_by": "tools/vectors/gen.mjs (Node ${process.version})",`,
    '"columns": ["f64 bits (hex)", "n.toFixed(3)", "n.toFixed(5)", "String(n)", "JSON.stringify(n)"],',
    '"cases": [',
    cases.map((c) => JSON.stringify(c)).join(",\n"),
    "]",
    "}",
    "",
  ].join("\n"),
);

// ---------------------------------------------------------------- nodeerr

const errors = [...getSystemErrorMap().entries()].map(([errno, [code, message]]) => ({ errno, code, message }));
errors.sort((a, b) => b.errno - a.errno);

const PLACEHOLDER = "<port>";
async function listenMessage() {
  const holder = createServer();
  await new Promise((res, rej) => holder.once("error", rej).listen(0, "127.0.0.1", res));
  const port = holder.address().port;
  const second = createServer();
  const message = await new Promise((res) => {
    second.once("error", (e) => res(e));
    second.listen(port, "127.0.0.1");
  });
  await new Promise((res) => holder.close(res));
  return { code: message.code, errno: message.errno, syscall: message.syscall, address: message.address, message: message.message.replaceAll(String(port), PLACEHOLDER) };
}
const tmp = mkdtempSync(join(tmpdir(), "vec-"));
const codeOf = (fn) => {
  try {
    fn();
  } catch (e) {
    return e.code;
  }
  throw new Error("expected an error");
};
const fs = {
  missingFile: codeOf(() => readFileSync(join(tmp, "missing.json"), "utf8")),
  directory: codeOf(() => readFileSync(tmp, "utf8")),
};
rmSync(tmp, { recursive: true, force: true });
const listen = await listenMessage();

writeFileSync(
  join(outDir, "nodeerr.json"),
  [
    "{",
    `"generated_by": "tools/vectors/gen.mjs (Node ${process.version}, ${process.platform})",`,
    '"errno_note": "util.getSystemErrorMap() keys are negative errno values",',
    `"listen_port_placeholder": ${JSON.stringify(PLACEHOLDER)},`,
    `"listen_eaddrinuse": ${JSON.stringify(listen)},`,
    `"fs_read_codes": ${JSON.stringify(fs)},`,
    '"errors": [',
    errors.map((e) => JSON.stringify(e)).join(",\n"),
    "]",
    "}",
    "",
  ].join("\n"),
);
console.log(`jsfmt cases: ${cases.length}, errno entries: ${errors.length}`);

// ---------------------------------------------------------------- status codes

// `http.STATUS_CODES`: the reason phrase of `res.writeHead(code)` (anything else is "unknown").
writeFileSync(
  join(outDir, "status_codes.json"),
  [
    "{",
    `"generated_by": "tools/vectors/gen.mjs (Node ${process.version})",`,
    '"codes": [',
    Object.entries(STATUS_CODES)
      .map(([code, reason]) => JSON.stringify({ code: Number(code), reason }))
      .join(",\n"),
    "]",
    "}",
    "",
  ].join("\n"),
);
console.log(`status codes: ${Object.keys(STATUS_CODES).length}`);
