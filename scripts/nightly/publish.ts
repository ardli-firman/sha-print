import { readdirSync, readFileSync, writeFileSync, existsSync } from "node:fs";
import { resolve } from "node:path";
import { execFileSync } from "node:child_process";
import { execGh, execGit } from "./git";
import {
  canAdvanceFeed,
  isIdenticalFeedMetadata,
  prepareFeedMetadata,
  validateFeedUpdate,
  type UpdaterMetadata,
} from "./feed";
import { determinePrunePlan, type GitHubReleaseItem, type PrunePlan } from "./prune";
import { parseNightlyVersion } from "./version";

export interface ReleaseClient {
  listReleases(): Promise<GitHubReleaseItem[]>;
  getFeedMetadata(feedTag: string): Promise<UpdaterMetadata | null>;
  uploadFeedAsset(feedTag: string, latestJsonPath: string): Promise<void>;
  deleteReleaseAndTag(tagName: string): Promise<void>;
}

/**
 * Concrete ReleaseClient implementation backed by GitHub CLI (`gh`).
 */
export class GhCliReleaseClient implements ReleaseClient {
  private cwd?: string;

  constructor(cwd?: string) {
    this.cwd = cwd;
  }

  async listReleases(): Promise<GitHubReleaseItem[]> {
    try {
      const output = execGh("release list --limit 100 --json tagName,name,isPrerelease,isDraft", this.cwd);
      return JSON.parse(output) as GitHubReleaseItem[];
    } catch (err) {
      console.warn("Failed to list releases via gh:", err);
      return [];
    }
  }

  async getFeedMetadata(feedTag: string): Promise<UpdaterMetadata | null> {
    try {
      // Use gh release view or gh api to fetch feed asset content
      const output = execGh(`release view "${feedTag}" --json assets`, this.cwd);
      const parsed = JSON.parse(output);
      const hasLatestJson = parsed.assets?.some(
        (a: { name: string }) => a.name === "latest.json",
      );
      if (!hasLatestJson) return null;

      // Download latest.json to a temp directory or download via gh release download
      const tempDir = resolve(this.cwd || process.cwd(), ".gh-feed-temp");
      execGh(`release download "${feedTag}" -p "latest.json" -D "${tempDir}" --clobber`, this.cwd);
      const content = readFileSync(resolve(tempDir, "latest.json"), "utf-8");
      return JSON.parse(content) as UpdaterMetadata;
    } catch {
      return null;
    }
  }

  async uploadFeedAsset(feedTag: string, latestJsonPath: string): Promise<void> {
    // Check if feed release exists
    let feedExists = false;
    try {
      execGh(`release view "${feedTag}"`, this.cwd);
      feedExists = true;
    } catch {
      feedExists = false;
    }

    if (!feedExists) {
      // Create feed holder release
      execGh(
        `release create "${feedTag}" "${latestJsonPath}" --title "ShaPrint Nightly Feed" --notes "Dedicated update feed holder for ShaPrint nightly channel" --prerelease`,
        this.cwd,
      );
    } else {
      // Upload with clobber to overwrite latest.json
      execGh(`release upload "${feedTag}" "${latestJsonPath}" --clobber`, this.cwd);
    }
  }

  async deleteReleaseAndTag(tagName: string): Promise<void> {
    execGh(`release delete "${tagName}" --yes --cleanup-tag`, this.cwd);
  }
}

/**
 * Updates the dedicated nightly feed with the new build's updater metadata.
 * Validates metadata and guarantees feed cannot move backward.
 */
export async function updateNightlyFeed(options: {
  client?: ReleaseClient;
  feedTag?: string;
  targetTag: string;
  latestJsonPath: string;
}): Promise<void> {
  const client = options.client || new GhCliReleaseClient();
  const feedTag = options.feedTag || "nightly";

  if (!existsSync(options.latestJsonPath)) {
    throw new Error(`latest.json not found at: ${options.latestJsonPath}`);
  }

  const rawContent = readFileSync(options.latestJsonPath, "utf-8");
  const rawMetadata = JSON.parse(rawContent) as UpdaterMetadata;

  const preparedMetadata = prepareFeedMetadata({
    rawMetadata,
    targetTag: options.targetTag,
  });

  const currentFeed = await client.getFeedMetadata(feedTag);
  const structureCheck = validateFeedUpdate({
    newMetadata: preparedMetadata,
    currentFeedMetadata: null,
  });
  if (!structureCheck.allowed) {
    throw new Error(`Feed update rejected: ${structureCheck.reason}`);
  }

  if (currentFeed && isIdenticalFeedMetadata(preparedMetadata, currentFeed)) {
    return;
  }

  const validation = validateFeedUpdate({
    newMetadata: preparedMetadata,
    currentFeedMetadata: currentFeed,
  });

  if (!validation.allowed) {
    throw new Error(`Feed update rejected: ${validation.reason}`);
  }

  // Write prepared metadata containing the versioned release URLs to disk
  writeFileSync(
    options.latestJsonPath,
    JSON.stringify(preparedMetadata, null, 2) + "\n",
    "utf-8",
  );

  // Upload to feed holder release
  await client.uploadFeedAsset(feedTag, options.latestJsonPath);
}

/**
 * Executes pruning according to a determined PrunePlan.
 * Defensively ensures neither feed holder nor stable releases are ever deleted.
 */
export async function executePrunePlan(
  plan: PrunePlan,
  client: ReleaseClient,
): Promise<number> {
  let deletedCount = 0;

  for (const rel of plan.toDelete) {
    // Defense: skip feed holder
    if (rel.tagName === "nightly" || rel.tagName === "nightly-feed") {
      continue;
    }

    // Defense: skip stable / non-prerelease
    if (!rel.isPrerelease) {
      continue;
    }

    // Defense: verify it is a valid nightly version tag
    if (!parseNightlyVersion(rel.tagName)) {
      continue;
    }

    try {
      await client.deleteReleaseAndTag(rel.tagName);
      deletedCount++;
    } catch (err) {
      console.warn(`Failed to delete release ${rel.tagName}:`, err);
    }
  }

  return deletedCount;
}

/**
 * High-level function to prune older nightly releases.
 */
export async function pruneOldNightlyReleases(options: {
  client?: ReleaseClient;
  activeFeedTag: string;
  retainCount?: number;
  feedHolderTag?: string;
}): Promise<number> {
  const client = options.client || new GhCliReleaseClient();
  const releases = await client.listReleases();

  const plan = determinePrunePlan({
    releases,
    activeFeedTag: options.activeFeedTag,
    retainCount: options.retainCount ?? 10,
    feedHolderTag: options.feedHolderTag || "nightly",
  });

  return executePrunePlan(plan, client);
}

export interface ExistingRelease {
  tagName: string;
  isDraft: boolean;
  isPrerelease: boolean;
}

export interface NightlyPublishClient {
  /** Returns the peeled commit SHA of a tag on the remote, or null if absent. */
  getRemoteTagCommit(tag: string): Promise<string | null>;
  /** Creates the annotated tag locally (verifying immutability if already present) and pushes it. */
  createAndPushTag(tag: string, targetSha: string): Promise<void>;
  /** Fetches existing release state for the tag, or null if no release exists yet. */
  getRelease(tag: string): Promise<ExistingRelease | null>;
  createDraftRelease(tag: string, title: string, notesFile: string): Promise<void>;
  updateDraftRelease(tag: string, title: string, notesFile: string): Promise<void>;
  uploadAssets(tag: string, assetPaths: string[]): Promise<void>;
  publishRelease(tag: string): Promise<void>;
}

export class GhCliPublishClient implements NightlyPublishClient {
  private cwd?: string;

  constructor(cwd?: string) {
    this.cwd = cwd;
  }

  async getRemoteTagCommit(tag: string): Promise<string | null> {
    const out = execGit(
      `git ls-remote --tags origin "refs/tags/${tag}" "refs/tags/${tag}^{}"`,
      this.cwd,
    );
    if (!out) return null;
    const lines = out
      .split("\n")
      .map((line) => line.trim())
      .filter(Boolean);
    const peeled = lines.find((line) => line.endsWith(`refs/tags/${tag}^{}`));
    const chosen = peeled || lines.find((line) => line.endsWith(`refs/tags/${tag}`));
    if (!chosen) return null;
    return chosen.split(/\s+/)[0] ?? null;
  }

  async createAndPushTag(tag: string, targetSha: string): Promise<void> {
    const scriptPath = resolve(this.cwd || process.cwd(), "scripts/nightly/tag-source.sh");
    execFileSync("bash", [scriptPath], {
      cwd: this.cwd,
      encoding: "utf-8",
      stdio: ["ignore", "pipe", "pipe"],
      env: { ...process.env, NIGHTLY_TAG: tag, TARGET_SHA: targetSha },
    });
    execGit(`git push origin "refs/tags/${tag}"`, this.cwd);
  }

  async getRelease(tag: string): Promise<ExistingRelease | null> {
    try {
      const out = execGh(`release view "${tag}" --json tagName,isDraft,isPrerelease`, this.cwd);
      const parsed = JSON.parse(out) as ExistingRelease;
      return {
        tagName: parsed.tagName,
        isDraft: Boolean(parsed.isDraft),
        isPrerelease: Boolean(parsed.isPrerelease),
      };
    } catch {
      return null;
    }
  }

  async createDraftRelease(tag: string, title: string, notesFile: string): Promise<void> {
    execFileSync(
      "gh",
      [
        "release",
        "create",
        tag,
        "--verify-tag",
        "--draft",
        "--prerelease",
        "--title",
        title,
        "--notes-file",
        notesFile,
      ],
      { cwd: this.cwd, encoding: "utf-8", stdio: ["ignore", "pipe", "pipe"] },
    );
  }

  async updateDraftRelease(tag: string, title: string, notesFile: string): Promise<void> {
    execFileSync(
      "gh",
      ["release", "edit", tag, "--title", title, "--notes-file", notesFile, "--prerelease"],
      { cwd: this.cwd, encoding: "utf-8", stdio: ["ignore", "pipe", "pipe"] },
    );
  }

  async uploadAssets(tag: string, assetPaths: string[]): Promise<void> {
    execFileSync("gh", ["release", "upload", tag, ...assetPaths, "--clobber"], {
      cwd: this.cwd,
      encoding: "utf-8",
      stdio: ["ignore", "pipe", "pipe"],
    });
  }

  async publishRelease(tag: string): Promise<void> {
    execFileSync("gh", ["release", "edit", tag, "--draft=false", "--prerelease"], {
      cwd: this.cwd,
      encoding: "utf-8",
      stdio: ["ignore", "pipe", "pipe"],
    });
  }
}

export function collectReleaseAssets(assetsDir: string): string[] {
  const entries = readdirSync(assetsDir);
  const setup = entries.find((name) => name.endsWith("-setup.exe"));
  const sig = setup ? entries.find((name) => name === `${setup}.sig`) : undefined;
  const latest = entries.find((name) => name === "latest.json");
  if (!setup || !sig || !latest) {
    throw new Error(
      `Expected *-setup.exe, *-setup.exe.sig, and latest.json in ${assetsDir}`,
    );
  }
  return [resolve(assetsDir, setup), resolve(assetsDir, sig), resolve(assetsDir, latest)];
}

/**
 * Idempotently tags the target commit, creates or reuses a matching draft release,
 * uploads signed assets with `--clobber`, and publishes the nightly prerelease.
 *
 * Immutable tags are strictly enforced: if `tag` already exists on the remote pointing
 * to a different commit SHA, publishing aborts immediately without modifying the tag.
 */
export async function publishNightlyRelease(options: {
  client?: NightlyPublishClient;
  tag: string;
  targetSha: string;
  title: string;
  notesFile: string;
  assetsDir?: string;
  assetPaths?: string[];
  cwd?: string;
}): Promise<"published" | "reused-draft-and-published" | "already-published"> {
  if (!parseNightlyVersion(options.tag)) {
    throw new Error(`Invalid nightly release tag: ${options.tag}`);
  }
  const client = options.client || new GhCliPublishClient(options.cwd);
  const assetPaths =
    options.assetPaths ??
    (options.assetsDir ? collectReleaseAssets(options.assetsDir) : []);
  if (assetPaths.length === 0) {
    throw new Error("At least one release asset is required");
  }

  const remoteCommit = await client.getRemoteTagCommit(options.tag);
  if (remoteCommit) {
    if (remoteCommit.toLowerCase() !== options.targetSha.toLowerCase()) {
      throw new Error(
        `Immutable tag '${options.tag}' already points to ${remoteCommit} (expected ${options.targetSha})`,
      );
    }
  } else {
    await client.createAndPushTag(options.tag, options.targetSha);
  }

  const existing = await client.getRelease(options.tag);
  if (existing) {
    if (!existing.isDraft) {
      if (!existing.isPrerelease) {
        throw new Error(
          `Existing published release '${options.tag}' is not a prerelease`,
        );
      }
      return "already-published";
    }
    await client.updateDraftRelease(options.tag, options.title, options.notesFile);
    await client.uploadAssets(options.tag, assetPaths);
    await client.publishRelease(options.tag);
    return "reused-draft-and-published";
  }

  await client.createDraftRelease(options.tag, options.title, options.notesFile);
  await client.uploadAssets(options.tag, assetPaths);
  await client.publishRelease(options.tag);
  return "published";
}
