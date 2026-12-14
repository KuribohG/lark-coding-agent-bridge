import { requireState } from '../kernel-state';
import type { WorkflowStore } from '../kernel-store';
import { SEARCH_ARCHIVE_ROWS, storedTerms } from '../search';
import type { WorkflowView } from '../types';
import type { ToolArgs, WorkflowTool } from './types';

type Read = <Result>(read: (state: WorkflowView) => Result) => Result;

interface Search<Row> {
  terms: string[];
  collect(state: WorkflowView, archived: Row[]): unknown;
}

export function archiveSearchTool<Row>(name: string, doc: string, kind: 'post' | 'workItem',
  input: (args: ToolArgs) => ToolArgs, prepare: (state: WorkflowView, args: ToolArgs) => Search<Row>): WorkflowTool {
  const run = (store: WorkflowStore, args: ToolArgs, read: Read) => {
    const request = read(state => {
      const plan = prepare(state, args);
      if (!state.archivedRecords?.[kind]) return { result: plan.collect(state, []) };
      return { workflowId: state.workflowId, plan };
    });
    if ('result' in request) return request.result;
    const { workflowId, plan } = request;
    return store.searchArchive(workflowId, kind, storedTerms(plan.terms), SEARCH_ARCHIVE_ROWS,
      rows => read(state => plan.collect(state, rows as Row[])));
  };
  return {
    name,
    main: { kind: 'read', doc, read: ({ store }, state, args) => {
      const { root, workflowId } = requireState(state);
      return run(store, input(args), read => read(requireState(store.state(root.scopeId, workflowId))));
    } },
    worker: {
      call: () => { throw new Error(`${name} runs outside a transaction`); },
      run: async ({ store }, _caller, args, bound) => run(store, args, bound),
    },
  };
}
