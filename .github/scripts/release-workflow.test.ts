import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";

interface Step {
  name?: string;
  uses?: string;
  if?: string;
  env?: Record<string, string>;
  with?: Record<string, unknown>;
  run?: string;
}
interface Job {
  if?: string;
  needs?: string;
  permissions?: Record<string, string>;
  steps: Step[];
}

const text = readFileSync(join(import.meta.dir, "..", "workflows", "release.yml"), "utf8");
const { jobs, ...top } = Bun.YAML.parse(text) as { jobs: Record<string, Job> };
const { preflight, build, sign, release } = jobs as Record<"preflight" | "build" | "sign" | "release", Job>;
const step = (job: Job, name: string): Step => {
  const s = job.steps.find((x) => x.name === name);
  if (!s) throw new Error(`no step named ${name}`);
  return s;
};
const TAG_PUSH = "github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')";
// Any way to reach a secret: secrets.X, secrets['X'], toJSON(secrets).
const usesSecrets = (x: unknown): boolean => /\bsecrets\b|SIGNING_PRIVATE_KEY/i.test(JSON.stringify(x));

describe("release workflow", () => {
  test("the build job, which runs third-party code, never gets the signing key or its password", () => {
    expect(usesSecrets(build)).toBe(false);
    // A workflow level env would reach every job.
    expect(usesSecrets(top)).toBe(false);
  });

  test("only the preflight check and the signing step get the secrets, and only when a tag is pushed", () => {
    expect(Object.keys(jobs).filter((name) => usesSecrets(jobs[name]))).toEqual(["preflight", "sign"]);
    expect(preflight.steps.map((s) => s.name)).toEqual(["Signing secrets are set"]);
    expect(sign.steps.filter(usesSecrets).map((s) => s.name)).toEqual(["Sign installer"]);
    expect(usesSecrets({ ...sign, steps: [] })).toBe(false);
    // Not on a manual run, which can be started on a tag too.
    expect(preflight.if).toBe(TAG_PUSH);
    expect(sign.if).toBe(TAG_PUSH);
  });

  test("the sign job restores no cache and runs no build, no tests and no install scripts", () => {
    expect(sign.steps.flatMap((s) => (s.uses ? [s.uses.split("@")[0]] : []))).toEqual([
      "actions/checkout",
      "oven-sh/setup-bun",
      "actions/download-artifact",
      "actions/upload-artifact",
    ]);
    expect(sign.steps.find((s) => s.uses?.startsWith("oven-sh/setup-bun@"))?.with?.["no-cache"]).toBe(true);
    const run = sign.steps.map((s) => s.run ?? "").join("\n");
    expect(run).not.toMatch(/\b(cargo|rustup|vite|npm|npx|bunx|bun x|bun test|bun run)\b/);
    expect(run.match(/bun (install|i|ci|add)\b.*/g)).toEqual(["bun install --frozen-lockfile --ignore-scripts"]);
  });

  test("a commit that is not on main is refused before anything is signed", () => {
    expect(sign.steps[0]!.name).toBe("Tagged commit is on main");
    expect(sign.steps[0]!.run).toContain("compare/main...$BUILT_SHA");
    expect(sign.steps[0]!.env?.BUILT_SHA).toBe("${{ github.sha }}");
    // The release job then only takes that commit.
    expect(step(release, "Create draft release").run).toContain('[ "$tag_sha" != "$BUILT_SHA" ]');
  });

  test("the jobs run in order, and a skipped preflight does not skip the build", () => {
    expect([build.needs, sign.needs, release.needs]).toEqual(["preflight", "build", "sign"]);
    expect(build.if).toBe("${{ !failure() && !cancelled() }}");
    expect(release.if).toBe(TAG_PUSH);
    expect(sign.permissions).toEqual({ contents: "read" });
  });

  test("the build makes no updater artifacts, which would need the key", () => {
    expect(step(build, "Build installer").run).toContain(`--config '{"bundle":{"createUpdaterArtifacts":false}}'`);
  });

  test("latest.json is checked against the configured key and the installer's bytes", () => {
    expect(step(sign, "Sign installer").run).toContain("node node_modules/@tauri-apps/cli/tauri.js signer sign --app-version");
    const run = step(sign, "Write latest.json").run ?? "";
    expect(run).toContain("--pubkey");
    expect(run).toContain("plugins.updater.pubkey");
    expect(run).toContain("--installer-file");
  });

  test("a tag with a suffix is published as a pre-release", () => {
    const run = step(release, "Create draft release").run;
    expect(run).toContain("*-*) pre=(--prerelease)");
    expect(run).toMatch(/gh release create .*\$\{pre\[@\]\+"\$\{pre\[@\]\}"\}/);
  });
});
