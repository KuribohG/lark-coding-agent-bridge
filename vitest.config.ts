import { fileURLToPath } from "node:url";
import type { File, Reporter, Task } from "vitest";
import { defineConfig } from "vitest/config";

function escapeGhaData(value: string): string {
  return value.replace(/%/g, "%25").replace(/\r/g, "%0D").replace(/\n/g, "%0A");
}

function escapeGhaProp(value: string): string {
  return escapeGhaData(value).replace(/:/g, "%3A").replace(/,/g, "%2C");
}

function walkTasks(tasks: Task[], prefix: string, out: Array<{ name: string; task: Task }>): void {
  for (const task of tasks) {
    const name = prefix ? `${prefix} > ${task.name}` : task.name;
    out.push({ name, task });
    if ("tasks" in task && Array.isArray(task.tasks)) walkTasks(task.tasks, name, out);
  }
}

// Vitest's built-in github-actions reporter silently drops failures that have no stack frame
// inside the repo (such as test/hook timeouts and worker crashes); emit annotations for them.
const stacklessGhaReporter: Reporter = {
  onFinished(files: File[] = [], errors: unknown[] = []) {
    const hasRepoFrame = (err: unknown): boolean => {
      const stacks = (err as { stacks?: Array<{ file?: string }> } | undefined)?.stacks;
      return Array.isArray(stacks) && stacks.some(frame => frame.file && !frame.file.includes("node_modules"));
    };
    for (const file of files) {
      const flat: Array<{ name: string; task: Task }> = [];
      walkTasks(file.tasks, file.name, flat);
      for (const { name, task } of flat) {
        if (task.result?.state !== "fail") continue;
        for (const err of task.result.errors ?? []) {
          if (hasRepoFrame(err)) continue;
          const msg = `${err.name ?? "Error"}: ${err.message ?? String(err)}`;
          console.log(`\n::error file=${escapeGhaProp(file.name)},title=${escapeGhaProp(name)}::${escapeGhaData(msg)}`);
        }
      }
    }
    for (const err of errors) {
      if (hasRepoFrame(err)) continue;
      const msg = err instanceof Error ? `${err.name}: ${err.message}` : String(err);
      console.log(`\n::error title=Unhandled error::${escapeGhaData(msg)}`);
    }
  },
};

// Match tsup's `.html` text loader (tsup.config.ts) so `import html from
// './generated/index.html'` returns the file's contents as a string under
// vitest too. Without this, vite's import-analysis tries to parse the built
// console HTML as JS and fails.
export default defineConfig({
  plugins: [
    {
      name: "html-string-loader",
      enforce: "pre",
      transform(code: string, id: string) {
        if (id.endsWith(".html")) {
          return { code: `export default ${JSON.stringify(code)};`, map: null };
        }
        return null;
      },
    },
  ],
  resolve: {
    // The bridge bundles the in-repo engine from source.
    alias: { "@kuribohg/agent-workflows": fileURLToPath(new URL("packages/workflow-engine/src/index.ts", import.meta.url)) },
  },
  test: {
    // Drop the credentials and private state directories the bridge injects
    // into agents, so a suite run from inside the bridge matches CI.
    setupFiles: ["tests/setup/agent-env.ts"],
    // GitHub's runners are ~3x slower than a dev box (Windows ~6x with Defender
    // and Git/process startup overhead), and cleanup hooks remove large Git trees.
    testTimeout: process.platform === "win32" ? 60_000 : 20_000,
    hookTimeout: process.platform === "win32" ? 60_000 : 30_000,
    ...(process.env.GITHUB_ACTIONS ? { reporters: ["default", "github-actions", stacklessGhaReporter] } : {}),
    // The workflow engine checks every commit against a rebuild of the workflow from its journal.
    env: { WORKFLOW_ENGINE_VERIFY: process.env.WORKFLOW_ENGINE_VERIFY ?? "1" },
    coverage: {
      provider: "v8",
      include: ["src/**/*.ts", "packages/*/src/**/*.ts"],
      // Re-export barrels have no logic of their own. The clients of the wsfs and giv daemons are tested only where the
      // daemon was built and a FUSE filesystem can be mounted, which is not every machine these numbers come from.
      exclude: ["src/index.ts", "src/runtime/public.ts", "src/channels/*/index.ts", "src/workflows/index.ts", "packages/*/src/index.ts", "packages/*/src/cli.ts",
        "packages/workflow-engine/src/engine/workspace-wsfs.ts", "packages/workflow-engine/src/engine/workspace-giv.ts"],
      reporter: ["text-summary", "json-summary", "json", "html"],
      // CI publishes the report even when a test fails.
      reportOnFailure: true,
      // Floor just under the current baseline so coverage cannot silently
      // regress; raise it as tests are added.
      thresholds: { lines: 83, statements: 83, branches: 81, functions: 89 },
    },
  },
});
