import { artifactTools } from './artifacts';
import { boardTools, swarmTools } from './board';
import { directTools } from './direct';
import { landingTools } from './landing';
import { lifecycleTools } from './lifecycle';
import { memberContextTools } from './members';
import { nestedWorkflowTools } from './nested-workflow';
import { steeringTools } from './steering';
import { todoTools } from './todos';
import type { MainTool, MemberPrompt, WorkerTool, WorkflowToolPlugin } from './types';
import { workQueueTools } from './work-queue';

/** Operations of earlier builds, and what does their work now: a session that still knows one is told. */
const REPLACED: Record<string, string> = {
  post_board: 'ask({to,text}) asks one member for an answer or an action, answer({ask,text}) answers an ask, and note({text,topic?}) records what nobody has to act on',
  set_charter: 'the main agent sets the goal with set_goal(text), and a lead writes how the work stands with set_status({text})',
  task_status: 'read_context returns the checkpoint and checkpointVersion',
};

/** Resolves operation names to their plugin implementations and assembles the matching agent instructions. */
export class WorkflowToolRegistry {
  private readonly mainTools = new Map<string, MainTool & { doc: string }>();
  private readonly workerTools = new Map<string, WorkerTool>();
  private readonly renamed = new Map<string, string>();

  constructor(private readonly plugins: readonly WorkflowToolPlugin[]) {
    const ids = new Set<string>();
    for (const plugin of plugins) {
      if (ids.has(plugin.id)) throw new Error(`Duplicate workflow tool plugin: ${plugin.id}`);
      ids.add(plugin.id);
      for (const tool of plugin.tools) {
        if (!tool.main && !tool.worker) throw new Error(`Workflow tool ${tool.name} has no caller`);
        if ((tool.main && this.mainTools.has(tool.name)) || (tool.worker && this.workerTools.has(tool.name))) {
          throw new Error(`Duplicate workflow tool: ${tool.name}`);
        }
        if (tool.main) this.mainTools.set(tool.name, tool.main);
        if (tool.worker) this.workerTools.set(tool.name, tool.worker);
        for (const alias of tool.aliases ?? []) {
          if (this.renamed.has(alias)) throw new Error(`Duplicate workflow tool: ${alias}`);
          this.renamed.set(alias, tool.name);
        }
      }
    }
    // An earlier name stands for one tool whoever calls it, so it may not also be the name of another.
    for (const alias of this.renamed.keys()) {
      if (this.mainTools.has(alias) || this.workerTools.has(alias)) throw new Error(`Duplicate workflow tool: ${alias}`);
    }
  }

  /** The current name of an operation that a caller may know by an earlier one. */
  canonical(name: string): string { return this.renamed.get(name) ?? name; }
  /** What to call instead of an operation that no longer exists, as the end of an error; empty for any other name. */
  replaced(name: string): string { return REPLACED[name] ? ` ${name} is no longer an operation: ${REPLACED[name]}.` : ''; }
  main(name: string): (MainTool & { doc: string }) | undefined { return this.mainTools.get(name); }
  worker(name: string): WorkerTool | undefined { return this.workerTools.get(name); }
  mainNames(): string[] { return [...this.mainTools.keys()]; }
  workerNames(): string[] { return [...this.workerTools.keys()]; }

  /**
   * The main agent's operation list, one signature per tool. The operations in `named` are listed by name alone: the
   * ones a turn cannot call, or whose parameters the same text explains.
   */
  mainOperations(named: readonly string[] = []): string {
    return [...this.mainTools].map(([name, tool]) => named.includes(name) ? name : tool.doc).join('；');
  }

  /** Keep plugin order, including where a lead's extra instructions follow the common ones. */
  memberInstructions(prompt: MemberPrompt): string[] {
    const lines: string[] = [];
    const add = (section: WorkflowToolPlugin['memberInstructions']) => {
      if (section) lines.push(typeof section === 'function' ? section(prompt) : section);
    };
    for (const plugin of this.plugins) {
      add(plugin.memberInstructions);
      if (prompt.role !== 'member') add(plugin.leadInstructions);
      if (prompt.role === 'lead') add(plugin.swarmLeadInstructions);
    }
    return lines;
  }

  nestedInstructions(): string[] {
    return this.plugins.flatMap(plugin => plugin.nestedInstructions ? [plugin.nestedInstructions] : []);
  }
}

export const BUILTIN_WORKFLOW_TOOLS = new WorkflowToolRegistry([
  lifecycleTools, artifactTools, steeringTools, memberContextTools, todoTools, boardTools, directTools, swarmTools, workQueueTools, landingTools, nestedWorkflowTools,
]);
