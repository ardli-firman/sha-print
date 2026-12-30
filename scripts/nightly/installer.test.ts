import { afterEach, beforeEach, expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { installerMetadata } from "./installer";

const version = "3.4.7-nightly.42";
const file = `ShaPrint_${version}_x64-setup.exe`;
let dir: string;

beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), "nightly-assets-"));
  writeFileSync(join(dir, file), "fixture");
});

afterEach(() => rmSync(dir, { recursive: true, force: true }));

const metadata = () => installerMetadata(dir, version, `v${version}`, "notes");

test("updater points to the immutable signed NSIS release", () => {
  writeFileSync(join(dir, file + ".sig"), "fixture-signature\r\n");
  const result = metadata();
  expect(result.version).toBe(version);
  expect(result.platforms["windows-x86_64"]).toEqual({
    signature: "fixture-signature",
    url: `https://github.com/ardli-firman/sha-print/releases/download/v${version}/${file}`,
  });
  expect(result.platforms["windows-x86_64-nsis"]).toEqual(result.platforms["windows-x86_64"]);
});

test("reject missing, empty or ambiguous assets and mismatched versions", () => {
  expect(metadata).toThrow();
  writeFileSync(join(dir, file + ".sig"), " ");
  expect(metadata).toThrow();
  writeFileSync(join(dir, file + ".sig"), "fixture-signature");
  expect(() => installerMetadata(dir, version, "v3.4.7", "")).toThrow();
  expect(() => installerMetadata(dir, "3.4.7-nightly.43", "v3.4.7-nightly.43", "")).toThrow();
  writeFileSync(join(dir, "extra-setup.exe"), "fixture");
  expect(metadata).toThrow();
});
