import { readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { UpdaterMetadata } from "./feed";
import { parseNightlyVersion } from "./version";

// Publishing is separate from the Windows build so a failed test cannot create a release.
export function installerMetadata(
  dir: string,
  version: string,
  tag: string,
  notes: string,
): UpdaterMetadata {
  if (!parseNightlyVersion(version) || tag !== `v${version}`) {
    throw new Error("Nightly tag and version must match");
  }
  const files = readdirSync(dir);
  const installer = files.find((name) => name.endsWith("-setup.exe"));
  if (
    files.length !== 2 ||
    !installer ||
    !/^[\w.-]+$/.test(installer) ||
    !installer.endsWith(`_${version}_x64-setup.exe`) ||
    !files.includes(`${installer}.sig`) ||
    !statSync(join(dir, installer)).size
  ) {
    throw new Error("Expected one versioned x64 NSIS installer and its signature");
  }
  const signature = readFileSync(join(dir, `${installer}.sig`), "utf8").trim();
  if (!signature) throw new Error("Empty updater signature");

  const asset = {
    signature,
    url: `https://github.com/ardli-firman/sha-print/releases/download/${tag}/${installer}`,
  };
  return {
    version,
    notes,
    pub_date: new Date().toISOString(),
    platforms: { "windows-x86_64": asset, "windows-x86_64-nsis": asset },
  };
}

if (import.meta.main) {
  const metadata = installerMetadata(
    "installer",
    process.env.NIGHTLY_VERSION ?? "",
    process.env.NIGHTLY_TAG ?? "",
    readFileSync("release-notes.md", "utf8"),
  );
  writeFileSync("installer/latest.json", JSON.stringify(metadata, null, 2) + "\n");
}
