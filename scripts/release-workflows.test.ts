import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

// Fork-owned: scripts/fork/sync-upstream.sh keeps this file and the fork workflows
// when merging upstream, whose publishing workflows do not exist in this fork.
const workflowDir = new URL("../.github/workflows/", import.meta.url);
const repoRoot = fileURLToPath(new URL("..", import.meta.url));
const load = (name: string): any => Bun.YAML.parse(readFileSync(new URL(`${name}.yml`, workflowDir), "utf8"));
const ci = load("fork-ci");
const checks = load("fork-checks");
const build = load("fork-build");
const release = load("fork-release");
const python = process.platform === "win32" ? "python" : "python3";
const runPython = (args: string[]): any => {
  const result = spawnSync(python, args, { cwd: repoRoot, encoding: "utf8" });
  expect(result.status).toBe(0);
  return JSON.parse(result.stdout);
};
const selectMatrix = (kind: string, optIn = ""): any[] =>
  runPython(["scripts/fork/matrix.py", kind, "--opt-in", optIn]);

describe("fork workflows", () => {
  test("only fork-owned workflows exist", () => {
    const workflows = readdirSync(workflowDir).filter((name) => /\.ya?ml$/.test(name));
    expect(workflows.length).toBeGreaterThan(0);
    expect(workflows.filter((name) => !name.startsWith("fork-"))).toEqual([]);
  });

  test("pushes and external pull requests run the shared checks on every platform", () => {
    expect(ci.on.push.branches).toEqual(["**"]);
    expect(ci.on.pull_request).toBeDefined();
    expect(ci.jobs.checks.uses).toBe("./.github/workflows/fork-checks.yml");
    expect(Object.keys(checks.on)).toEqual(["workflow_call"]);
    expect(checks.jobs.check.strategy.matrix.include).toBe("${{ fromJSON(needs.matrix.outputs.checks) }}");
    expect(selectMatrix("checks").map((entry: any) => entry.os)).toEqual([
      "ubuntu-latest",
      "windows-2022",
      "windows-11-arm",
    ]);
    expect(checks.jobs["windows-package"].strategy.matrix.include.map((entry: any) => entry.architecture)).toEqual([
      "x86_64",
      "arm64",
    ]);
  });

  test("macOS is opt-in everywhere and off by default", () => {
    const switchInput = { type: "boolean", default: false };
    expect(ci.on.workflow_dispatch.inputs.macos).toMatchObject(switchInput);
    expect(ci.jobs.checks.with.macos).toBe("${{ inputs.macos == true || vars.FORK_MACOS == 'true' }}");
    expect(checks.on.workflow_call.inputs.macos).toMatchObject(switchInput);
    expect(build.on.workflow_call.inputs.macos).toMatchObject(switchInput);
    expect(build.on.workflow_dispatch.inputs.macos).toMatchObject(switchInput);
    expect(release.on.workflow_dispatch.inputs.macos).toMatchObject(switchInput);
    expect(release.jobs.checks.with.macos).toBe("${{ needs.plan.outputs.macos == 'true' }}");
    expect(release.jobs.build.with.macos).toBe("${{ needs.plan.outputs.macos == 'true' }}");

    for (const kind of ["checks", "builds", "installs"]) {
      const os = (optIn: string) => selectMatrix(kind, optIn).map((entry: any) => entry.os);
      expect(os("")).not.toContain("macos-latest");
      expect(os("macos")).toContain("macos-latest");
    }
  });

  test("release builds exactly the assets the manifest tooling publishes", () => {
    const expected = runPython([
      "-c",
      "import json, scripts.preview as p; print(json.dumps(sorted(p.EXPECTED_ASSET_NAMES.values())))",
    ]);
    expect(build.jobs.build.strategy.matrix.include).toBe("${{ fromJSON(needs.matrix.outputs.builds) }}");
    expect(selectMatrix("builds", "macos").map((entry: any) => entry.asset).sort()).toEqual(expected);
  });

  test("publishing waits for checks and builds that only follow this fork", () => {
    expect(release.on.push).toEqual({ tags: ["fork-*"] });
    expect(release.on).toHaveProperty("workflow_dispatch");
    expect(release.permissions).toEqual({ contents: "read" });
    expect(release.jobs.checks.uses).toBe("./.github/workflows/fork-checks.yml");
    expect(release.jobs.build.uses).toBe("./.github/workflows/fork-build.yml");
    expect(release.jobs.publish.needs).toEqual(["plan", "checks", "build"]);
    expect(release.jobs.publish.permissions).toEqual({ contents: "write" });
    expect(release.jobs["verify-install"].needs).toEqual(["plan", "publish"]);

    const env = build.jobs.build.env;
    expect(env.HERDR_BUILD_CHANNEL).toBe("preview");
    expect(env.HERDR_FIXED_UPDATE_CHANNEL).toBe("preview");
    expect(env.HERDR_PREVIEW_MANIFEST_URL).toBe(
      "https://github.com/${{ github.repository }}/releases/latest/download/preview.json",
    );
  });
});
