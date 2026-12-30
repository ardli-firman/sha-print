import { execFileSync } from "node:child_process";
import { appendFileSync, existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync } from "node:fs";
import { delimiter, join, resolve } from "node:path";

const root = resolve(import.meta.dir, "..");
const args = process.argv.slice(2);
const mode = args.shift();
const integration = args.includes("--integration");
const cold = args.includes("--cold");
if (!["run", "bench"].includes(mode ?? "") ||
    args.some(arg => !["--integration", "--cold"].includes(arg)) ||
    (cold && mode !== "bench")) {
  throw new Error("Usage: bun scripts/test-runner.ts run|bench [--integration] [--cold (bench only)]");
}

// Keep a project-local installation usable without changing the user's PATH.
const tools = join(root, "target", "tools", "nextest");
const env = { ...process.env };
if (!Bun.which("cargo-nextest") && existsSync(tools)) {
  env.PATH = tools + delimiter + (process.env.PATH ?? "");
}
const targets = integration
  ? readdirSync(join(root, "tests")).filter(f => f.endsWith(".rs")).sort()
      .flatMap(f => ["--test", f.slice(0, -3)])
  : ["--lib", "--bins", "--tests"];
const profile = process.env.CI ? "ci" : "default";
const runners = {
  cargo: ["test", "--locked", "--no-fail-fast", ...targets],
  nextest: ["nextest", "run", "--locked", "--profile", profile, ...targets],
};
type Runner = keyof typeof runners;

async function cargo(command: string[], extra: Record<string, string> = {}) {
  const start = performance.now();
  const child = Bun.spawn(["cargo", ...command], {
    cwd: root, env: { ...env, ...extra }, stdout: "inherit", stderr: "inherit",
  });
  const exit = await child.exited;
  if (exit !== 0) throw new Error(`cargo ${command.join(" ")} failed (${exit})`);
  return (performance.now() - start) / 1000;
}

async function coldRun(runner: Runner) {
  // Only the temporary build artifacts are cold. Both runners share fetched crates.
  mkdirSync(join(root, "target"), { recursive: true });
  const dir = mkdtempSync(join(root, "target", "cold-"));
  try {
    return await cargo(runners[runner], { CARGO_TARGET_DIR: dir });
  } finally {
    rmSync(dir, { recursive: true, force: true, maxRetries: 3 });
  }
}

async function benchmark() {
  const rows = ["| Run | Cargo (s) | Nextest (s) | Time saved |", "|---|---:|---:|---:|"];
  function row(label: string, baseline: number, next: number) {
    const saved = (1 - next / baseline) * 100;
    rows.push(`| ${label} | ${baseline.toFixed(2)} | ${next.toFixed(2)} | ${saved.toFixed(1)}% |`);
  }
  if (cold) {
    const host = execFileSync("rustc", ["--print", "host-tuple"], { encoding: "utf8" }).trim();
    await cargo(["fetch", "--locked", "--target", host]);
    row("Empty target", await coldRun("cargo"), await coldRun("nextest"));
  }
  await cargo(["test", "--locked", "--no-run", ...targets]);
  const times: Record<Runner, number[]> = { cargo: [], nextest: [] };
  for (let i = 0; i < 3; i++) {
    const order: Runner[] = i % 2 ? ["nextest", "cargo"] : ["cargo", "nextest"];
    for (const name of order) times[name].push(await cargo(runners[name]));
    row(`Warm ${i + 1}`, times.cargo[i], times.nextest[i]);
  }
  const median = (samples: number[]) => samples.sort((a, b) => a - b)[1];
  row("Warm median", median(times.cargo), median(times.nextest));
  const scope = integration ? "integration only" : "unit + integration";
  const report = [`### Rust tests (${process.platform}, ${scope})`, "", ...rows, ""].join("\n");
  console.log(report);
  if (process.env.GITHUB_STEP_SUMMARY) appendFileSync(process.env.GITHUB_STEP_SUMMARY, report);
}

await cargo(["nextest", "--version"]);
if (mode === "bench") await benchmark();
else await cargo(runners.nextest);
// Stable nextest does not execute doctests. Keep them outside both timings.
if (!integration) await cargo(["test", "--locked", "--doc"]);
