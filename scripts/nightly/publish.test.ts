import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  executePrunePlan,
  publishNightlyRelease,
  updateNightlyFeed,
  type ExistingRelease,
  type NightlyPublishClient,
  type ReleaseClient,
} from "./publish";
import type { UpdaterMetadata } from "./feed";
import type { PrunePlan } from "./prune";

describe("prune automation execution", () => {
  it("executes release and tag deletion for planned items only", async () => {
    const deletedReleases: string[] = [];

    const mockClient: ReleaseClient = {
      listReleases: async () => [],
      getFeedMetadata: async () => null,
      uploadFeedAsset: async () => {},
      deleteReleaseAndTag: async (tag: string) => {
        deletedReleases.push(tag);
      },
    };

    const plan: PrunePlan = {
      toRetain: [
        { tagName: "v3.4.0-nightly.3", isPrerelease: true },
        { tagName: "v3.4.0-nightly.2", isPrerelease: true },
      ],
      toDelete: [
        { tagName: "v3.4.0-nightly.1", isPrerelease: true },
        { tagName: "v3.4.0-nightly.0", isPrerelease: true },
      ],
      feedHolder: { tagName: "nightly", isPrerelease: true },
      stableReleases: [{ tagName: "v3.4.0", isPrerelease: false }],
    };

    const count = await executePrunePlan(plan, mockClient);
    expect(count).toBe(2);
    expect(deletedReleases).toEqual(["v3.4.0-nightly.1", "v3.4.0-nightly.0"]);
  });

  it("never deletes feed holder or stable releases even if erroneously passed in toDelete", async () => {
    const deletedReleases: string[] = [];

    const mockClient: ReleaseClient = {
      listReleases: async () => [],
      getFeedMetadata: async () => null,
      uploadFeedAsset: async () => {},
      deleteReleaseAndTag: async (tag: string) => {
        deletedReleases.push(tag);
      },
    };

    const plan: PrunePlan = {
      toRetain: [],
      toDelete: [
        { tagName: "nightly", isPrerelease: true },
        { tagName: "v3.4.0", isPrerelease: false },
        { tagName: "v3.4.0-nightly.1", isPrerelease: true },
      ],
      stableReleases: [],
    };

    const count = await executePrunePlan(plan, mockClient);
    expect(count).toBe(1);
    expect(deletedReleases).toEqual(["v3.4.0-nightly.1"]);
  });
});

describe("nightly release publish and retry idempotency", () => {
  const tag = "v3.4.7-nightly.42";
  const targetSha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  const otherSha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
  const assets = ["installer/ShaPrint_3.4.7-nightly.42_x64-setup.exe", "installer/latest.json"];

  function createFakePublishClient(initial?: {
    remoteTagCommit?: string | null;
    release?: ExistingRelease | null;
    failUploadOnce?: boolean;
  }) {
    let remoteTagCommit = initial?.remoteTagCommit ?? null;
    let release = initial?.release ?? null;
    let failUploadOnce = initial?.failUploadOnce ?? false;
    const events: string[] = [];

    const client: NightlyPublishClient = {
      getRemoteTagCommit: async () => remoteTagCommit,
      createAndPushTag: async (t, sha) => {
        events.push(`tag:${t}@${sha}`);
        remoteTagCommit = sha;
      },
      getRelease: async () => release,
      createDraftRelease: async (t) => {
        events.push(`create-draft:${t}`);
        release = { tagName: t, isDraft: true, isPrerelease: true };
      },
      updateDraftRelease: async (t) => {
        events.push(`update-draft:${t}`);
      },
      uploadAssets: async (t, paths) => {
        events.push(`upload:${t}:${paths.length}`);
        if (failUploadOnce) {
          failUploadOnce = false;
          throw new Error("transient upload network error");
        }
      },
      publishRelease: async (t) => {
        events.push(`publish:${t}`);
        release = { tagName: t, isDraft: false, isPrerelease: true };
      },
    };

    return { client, events };
  }

  it("publishes a fresh nightly tag, draft release, assets, and final prerelease", async () => {
    const { client, events } = createFakePublishClient();

    const outcome = await publishNightlyRelease({
      client,
      tag,
      targetSha,
      title: `ShaPrint ${tag} (Nightly)`,
      notesFile: "release-notes.md",
      assetPaths: assets,
    });

    expect(outcome).toBe("published");
    expect(events).toEqual([
      `tag:${tag}@${targetSha}`,
      `create-draft:${tag}`,
      `upload:${tag}:2`,
      `publish:${tag}`,
    ]);
  });

  it("recovers cleanly on retry after an asset upload failure by reusing the verified tag and draft release", async () => {
    const { client, events } = createFakePublishClient({ failUploadOnce: true });

    await expect(
      publishNightlyRelease({
        client,
        tag,
        targetSha,
        title: `ShaPrint ${tag} (Nightly)`,
        notesFile: "release-notes.md",
        assetPaths: assets,
      }),
    ).rejects.toThrow("transient upload network error");

    const retryOutcome = await publishNightlyRelease({
      client,
      tag,
      targetSha,
      title: `ShaPrint ${tag} (Nightly)`,
      notesFile: "release-notes.md",
      assetPaths: assets,
    });

    expect(retryOutcome).toBe("reused-draft-and-published");
    expect(events).toEqual([
      `tag:${tag}@${targetSha}`,
      `create-draft:${tag}`,
      `upload:${tag}:2`,
      // Second attempt reuses existing remote tag and draft release:
      `update-draft:${tag}`,
      `upload:${tag}:2`,
      `publish:${tag}`,
    ]);
  });

  it("treats an already-published prerelease for the same tag and commit as idempotent without re-uploading", async () => {
    const { client, events } = createFakePublishClient({
      remoteTagCommit: targetSha,
      release: { tagName: tag, isDraft: false, isPrerelease: true },
    });

    const outcome = await publishNightlyRelease({
      client,
      tag,
      targetSha,
      title: `ShaPrint ${tag} (Nightly)`,
      notesFile: "release-notes.md",
      assetPaths: assets,
    });

    expect(outcome).toBe("already-published");
    expect(events).toEqual([]);
  });

  it("refuses to overwrite or reuse an immutable tag that points to a different commit SHA", async () => {
    const { client, events } = createFakePublishClient({
      remoteTagCommit: otherSha,
    });

    await expect(
      publishNightlyRelease({
        client,
        tag,
        targetSha,
        title: `ShaPrint ${tag} (Nightly)`,
        notesFile: "release-notes.md",
        assetPaths: assets,
      }),
    ).rejects.toThrow(/Immutable tag/);
    expect(events).toEqual([]);
  });

  it("rejects an existing published non-prerelease release", async () => {
    const { client } = createFakePublishClient({
      remoteTagCommit: targetSha,
      release: { tagName: tag, isDraft: false, isPrerelease: false },
    });

    await expect(
      publishNightlyRelease({
        client,
        tag,
        targetSha,
        title: `ShaPrint ${tag} (Nightly)`,
        notesFile: "release-notes.md",
        assetPaths: assets,
      }),
    ).rejects.toThrow(/not a prerelease/);
  });
});

describe("nightly feed update retry idempotency", () => {
  const version = "3.4.7-nightly.42";
  const tag = `v${version}`;
  const url = `https://github.com/ardli-firman/sha-print/releases/download/${tag}/ShaPrint_${version}_x64-setup.exe`;
  const baseMetadata: UpdaterMetadata = {
    version,
    notes: "notes",
    pub_date: "2026-12-30T00:00:00.000Z",
    platforms: {
      "windows-x86_64": { signature: "sig-42", url },
      "windows-x86_64-nsis": { signature: "sig-42", url },
    },
  };

  let tempDir: string;
  let latestJsonPath: string;

  beforeEach(() => {
    tempDir = mkdtempSync(join(tmpdir(), "nightly-feed-retry-"));
    latestJsonPath = join(tempDir, "latest.json");
    writeFileSync(latestJsonPath, JSON.stringify(baseMetadata, null, 2));
  });

  afterEach(() => {
    rmSync(tempDir, { recursive: true, force: true });
  });

  it("treats an identical already-updated feed (same version, URLs, signatures) as an idempotent retry success", async () => {
    let uploads = 0;
    const client: ReleaseClient = {
      listReleases: async () => [],
      getFeedMetadata: async () => ({
        ...baseMetadata,
        pub_date: "2026-12-30T00:05:00.000Z", // different timestamp on retry
      }),
      uploadFeedAsset: async () => {
        uploads++;
      },
      deleteReleaseAndTag: async () => {},
    };

    await updateNightlyFeed({
      client,
      feedTag: "nightly",
      targetTag: tag,
      latestJsonPath,
    });

    expect(uploads).toBe(0);
  });

  it("rejects same-version feed metadata when signature or URL conflicts", async () => {
    let uploads = 0;
    const client: ReleaseClient = {
      listReleases: async () => [],
      getFeedMetadata: async () => ({
        ...baseMetadata,
        platforms: {
          "windows-x86_64": { signature: "different-sig", url },
          "windows-x86_64-nsis": { signature: "different-sig", url },
        },
      }),
      uploadFeedAsset: async () => {
        uploads++;
      },
      deleteReleaseAndTag: async () => {},
    };

    await expect(
      updateNightlyFeed({
        client,
        feedTag: "nightly",
        targetTag: tag,
        latestJsonPath,
      }),
    ).rejects.toThrow(/Feed update rejected/);
    expect(uploads).toBe(0);
  });

  it("still rejects downgrades to an older version", async () => {
    let uploads = 0;
    const client: ReleaseClient = {
      listReleases: async () => [],
      getFeedMetadata: async () => ({
        ...baseMetadata,
        version: "3.4.7-nightly.43",
      }),
      uploadFeedAsset: async () => {
        uploads++;
      },
      deleteReleaseAndTag: async () => {},
    };

    await expect(
      updateNightlyFeed({
        client,
        feedTag: "nightly",
        targetTag: tag,
        latestJsonPath,
      }),
    ).rejects.toThrow(/cannot move feed backward/);
    expect(uploads).toBe(0);
  });
});
