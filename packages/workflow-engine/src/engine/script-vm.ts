import { getQuickJS, type QuickJSDeferredPromise, type QuickJSHandle } from 'quickjs-emscripten';
import { SCRIPT_MAX_FANOUT, SCRIPT_MAX_KEYED_CALLS, SCRIPT_MEMORY_BYTES } from './limits';
import { SCRIPT_MAX_TEXT } from './script-contract';
import { REVIEW_HELPER } from './review-helper';
import { DISCUSS_HELPER } from './discuss-helper';

/** A worker's own failure; agent() resolves it to null unless the call sets onError:'throw'. */
export class WorkflowAgentFailure extends Error {
  override name = 'WorkflowAgentFailure';
}

export interface ScriptProgramInput {
  source: string;
  args: unknown;
  signal: AbortSignal;
  agent(call: unknown): Promise<unknown>;
  mailbox?(call: unknown): Promise<unknown>;
  work?(call: unknown): Promise<unknown>;
  workspace?(call: unknown): Promise<unknown>;
  control?(call: unknown): Promise<unknown>;
  progress(kind: 'phase' | 'log', text: string): void;
}

const PRELUDE = `(() => {
  'use strict';
  const invoke = __bridgeAgent;
  const mail = __bridgeMailbox;
  const work = __bridgeWork;
  const workspace = __bridgeWorkspace;
  const control = __bridgeControl;
  const progress = __bridgeProgress;
  delete globalThis.__bridgeAgent;
  delete globalThis.__bridgeMailbox;
  delete globalThis.__bridgeWork;
  delete globalThis.__bridgeWorkspace;
  delete globalThis.__bridgeControl;
  delete globalThis.__bridgeProgress;
  const failureMode = options => {
    const mode = options.onError === undefined ? 'null' : options.onError;
    if (mode !== 'null' && mode !== 'throw') throw new TypeError("onError must be 'null' or 'throw'");
    return mode;
  };
  // Failures stay visible in status; the log line records why a script value is null.
  const softFailure = (mode, label, error) => {
    if (mode === 'throw') throw error;
    try { progress('log', label + ' failed; returning null: ' + (error && error.message ? error.message : String(error)), true); } catch {}
    return null;
  };
  const strictParallel = tasks => Promise.all(tasks.map(task => task()));
  globalThis.agent = (prompt, options = {}) => {
    if (typeof prompt !== 'string' || !options || typeof options !== 'object' || Array.isArray(options)) throw new TypeError('agent(prompt, options) expected');
    const { onError, ...call } = options;
    const mode = failureMode(options);
    return invoke(JSON.stringify({...call, prompt})).then(JSON.parse, error => {
      if (error && error.name === 'WorkflowAgentFailure') return softFailure(mode, 'agent ' + call.key, error);
      throw error;
    });
  };
  for (const [name,kind] of Object.entries({createWorkspace:'create',snapshotWorkspace:'snapshot',freezeWorkspace:'freeze',approveChange:'approve',integrateChanges:'integrate',checkWorkspace:'check',tapWorkspace:'tap',acceptIntegration:'accept',cleanupWorkspace:'cleanup',configureLanding:'landing'})) {
    globalThis[name] = options => workspace(JSON.stringify({...options,kind})).then(JSON.parse);
  }
  ${REVIEW_HELPER}
  ${DISCUSS_HELPER}
  globalThis.post = (text, options = {}) => mail(JSON.stringify({...options, kind: 'post', text})).then(JSON.parse);
  globalThis.readBoard = (options = {}) => mail(JSON.stringify({...options, kind: 'board'})).then(JSON.parse);
  globalThis.send = (member, text, options = {}) => {
    if (options && Object.hasOwn(options, 'relayFrom')) throw new TypeError('send() cannot choose a sender');
    return mail(JSON.stringify({...options, kind: 'send', member, text})).then(JSON.parse);
  };
  const controlCall = input => control(JSON.stringify(input)).then(JSON.parse);
  globalThis.startAgent = (prompt, options = {}) => controlCall({...options, kind:'start', prompt});
  globalThis.joinTask = task => controlCall({kind:'join', taskId:task.taskId});
  globalThis.cancelTask = (task, options = {}) => controlCall({...options, kind:'cancel', taskId:task.taskId});
  globalThis.waitFor = options => controlCall({...options, kind:'wait'});
  globalThis.waitWork = (itemId, options = {}) => waitFor({...options, any:[{kind:'work',itemId}]}).then(event=>event.value);
  globalThis.sleep = (afterMs, options = {}) => waitFor({...options, any:[{kind:'timer',afterMs}]}).then(event=>event.value);
  globalThis.receive = (member, options = {}) => {
    if (options.timeoutMs === undefined) return mail(JSON.stringify({...options, kind:'receive', member})).then(JSON.parse);
    const {key, timeoutMs, ...match} = options;
    return waitFor({key, any:[{...match,kind:'message',member},{kind:'timer',afterMs:timeoutMs}]}).then(event=>event.kind === 'message' ? event.value : []);
  };
  globalThis.raceTasks = async (tasks, options = {}) => {
    if (!Array.isArray(tasks) || !tasks.length || tasks.length > 16) throw new TypeError('raceTasks needs 1–16 task handles');
    const key = options.key;
    const event = await waitFor({key,any:tasks.map(task=>({kind:'task',taskId:task.taskId}))});
    await Promise.all(tasks.map((task,index)=>index === event.index ? null : controlCall({kind:'raceCancel',key,index,taskId:task.taskId})));
    return {index:event.index,value:await joinTask(tasks[event.index])};
  };
  globalThis.enqueueWork = (item) => {
    if (!item || typeof item !== 'object' || Array.isArray(item)) throw new TypeError('enqueueWork(item) expected');
    return work(JSON.stringify({...item, kind: 'enqueue'})).then(JSON.parse);
  };
  globalThis.workStatus = (options = {}) => work(JSON.stringify({...options, kind: 'status'})).then(JSON.parse);
  globalThis.swarm = (task, options) => {
    if (typeof task !== 'string' || !options || typeof options !== 'object' || Array.isArray(options)) throw new TypeError('swarm(task, options) expected');
    const { onError, ...spec } = options;
    const mode = failureMode(options);
    return work(JSON.stringify({...spec, task, kind: 'swarm'})).then(JSON.parse).catch(error => softFailure(mode, 'swarm ' + spec.key, error));
  };
  globalThis.closeWorkQueue = (options) => {
    if (!options || typeof options !== 'object' || Array.isArray(options)) throw new TypeError('closeWorkQueue({key}) expected');
    return work(JSON.stringify({...options, kind: 'close'})).then(JSON.parse);
  };
  globalThis.parallel = tasks => {
    if (!Array.isArray(tasks) || tasks.length > ${SCRIPT_MAX_FANOUT} || tasks.some(task => typeof task !== 'function')) throw new TypeError('parallel expects a bounded array of functions');
    return Promise.all(tasks.map((task, index) => Promise.resolve().then(task).catch(error => softFailure('null', 'parallel item ' + index, error))));
  };
  globalThis.pipeline = (items, ...stages) => {
    if (!Array.isArray(items) || items.length > ${SCRIPT_MAX_FANOUT} || stages.length === 0 || stages.some(stage => typeof stage !== 'function')) throw new TypeError('pipeline expects items and stage functions');
    // A failing stage drops its item to null and skips its remaining stages.
    return Promise.all(items.map(async (item, index) => {
      try {
        let value = item;
        for (const stage of stages) value = await stage(value, index);
        return value;
      } catch (error) { return softFailure('null', 'pipeline item ' + index, error); }
    }));
  };
  globalThis.allowWrites = paths => {
    if (!Array.isArray(paths)) throw new TypeError('allowWrites([path, ...]) expected');
    return work(JSON.stringify({kind: 'writes', paths})).then(JSON.parse);
  };
  globalThis.phase = text => progress('phase', String(text));
  globalThis.log = text => progress('log', String(text));
  globalThis.Date = undefined;
  Math.random = () => { throw new Error('Pass randomness through args for reproducible replay'); };
  Object.freeze(Math);
})();`;

const CPU_BASE_MS = 2000;
const CPU_MS_PER_CALL = 5;
const JOBS_BASE = 100_000;
const JOBS_PER_CALL = 256;
const PROGRESS_BASE = 100;
const QUICK_CALLS_PER_CALL = 16;

/** A guest interpreter with JSON-only host calls; no host objects or module loader. */
export async function runScriptProgram(input: ScriptProgramInput): Promise<string> {
  input.signal.throwIfAborted();
  const quickjs = await getQuickJS();
  input.signal.throwIfAborted();
  const runtime = quickjs.newRuntime();
  runtime.setMemoryLimit(SCRIPT_MEMORY_BYTES);
  runtime.setMaxStackSize(512 * 1024);
  const context = runtime.newContext();
  let disposed = false;
  let sliceDeadline = 0;
  let cpuMs = 0;
  // A script may run for as many agent calls as its workflow allows, so its own budgets grow with the agent calls
  // and waits that have come back; a script spinning without them still stops at the base budgets.
  let answered = 0;
  const cpuBudget = () => CPU_BASE_MS + CPU_MS_PER_CALL * answered;
  let mailboxCalls = 0;
  let workCalls = 0;
  let workspaceCalls = 0;
  let progressCount = 0;
  let noteCount = 0;
  let notesLeftOut = false;
  let pending = 0;
  let hostError: unknown;
  let jobCount = 0;
  let wake: (() => void) | undefined;
  let promise: QuickJSHandle | undefined;
  const deferreds = new Set<QuickJSDeferredPromise>();
  runtime.setInterruptHandler(() => input.signal.aborted || performance.now() >= sliceDeadline || cpuMs > cpuBudget());
  const guest = <T>(action: () => T): T => {
    if (cpuMs > cpuBudget()) throw new Error('Script CPU budget reached');
    const start = performance.now();
    sliceDeadline = start + 100;
    try { return action(); } finally { cpuMs += performance.now() - start; }
  };
  const onAbort = () => wake?.();
  input.signal.addEventListener('abort', onAbort, { once: true });
  const install = (name: string, fn: Parameters<typeof context.newFunction>[1]) => {
    const handle = context.newFunction(name, fn);
    context.setProp(context.global, name, handle);
    handle.dispose();
  };
  try {
    const installAsync = (name: string, invoke: (call: unknown) => Promise<unknown>) => install(name, payload => {
      // Agent calls are bounded by the workflow's own budget (maxAgents), which the kernel enforces.
      // Calls that wait for work to happen: agents and task or event waits. The other calls return at once, so
      // their number is bounded relative to these, which stops a script that only spins.
      const waits = name === '__bridgeAgent' || name === '__bridgeControl';
      const count = waits ? 0 : name === '__bridgeMailbox' ? ++mailboxCalls : name === '__bridgeWorkspace' ? ++workspaceCalls : ++workCalls;
      if (count > SCRIPT_MAX_KEYED_CALLS + QUICK_CALLS_PER_CALL * answered) throw new Error('Script call limit reached');
      const text = context.getString(payload);
      if (text.length > SCRIPT_MAX_TEXT + 2000) throw new Error('agent input exceeds size limit');
      const call: unknown = JSON.parse(text);
      const deferred = context.newPromise();
      deferreds.add(deferred);
      pending++;
      const settle = (value: unknown, failed: boolean, name?: string) => {
        pending--;
        if (disposed) return;
        if (waits) answered++;
        let encoded: string;
        try {
          encoded = failed ? String(value) : JSON.stringify(value ?? null);
          if (encoded.length > SCRIPT_MAX_TEXT) throw new Error('Agent output exceeds size limit');
        } catch (error) { failed = true; encoded = String(error); }
        try {
          const message = encoded.slice(0, 2000);
          const handle = failed ? (name ? context.newError({ name, message }) : context.newError(message)) : context.newString(encoded);
          try { if (failed) deferred.reject(handle); else deferred.resolve(handle); }
          finally { handle.dispose(); deferreds.delete(deferred); deferred.dispose(); }
        } finally { wake?.(); }
      };
      void Promise.resolve().then(() => { input.signal.throwIfAborted(); return invoke(call); }).then(
        value => settle(value, false),
        error => settle(error instanceof Error ? error.message : String(error), true, error instanceof WorkflowAgentFailure ? error.name : undefined),
      ).catch(error => { hostError = error; wake?.(); });
      return deferred.handle;
    });
    installAsync('__bridgeAgent', input.agent);
    installAsync('__bridgeMailbox', call => {
      if (!input.mailbox) throw new Error('Mailbox host is unavailable');
      return input.mailbox(call);
    });
    installAsync('__bridgeWork', call => {
      if (!input.work) throw new Error('Work queue host is unavailable');
      return input.work(call);
    });
    installAsync('__bridgeControl', call => {
      if (!input.control) throw new Error('Script control host is unavailable');
      return input.control(call);
    });
    installAsync('__bridgeWorkspace', call => {
      if (!input.workspace) throw new Error('Workspace host is unavailable');
      return input.workspace(call);
    });
    install('__bridgeProgress', (kind, value, note) => {
      // The prelude's own lines about calls that failed are counted apart from the script's: a batch that fails
      // whole would otherwise spend the script's budget and end it at its next log(). Past their budget they are
      // left out, and one line says so.
      if (note) {
        if (++noteCount > PROGRESS_BASE + answered) {
          if (!notesLeftOut) input.progress('log', 'more calls failed; further lines about failed calls are left out');
          notesLeftOut = true;
          return;
        }
        notesLeftOut = false;
      } else if (++progressCount > PROGRESS_BASE + answered) throw new Error('Script progress limit reached');
      const name = context.getString(kind);
      if (name !== 'phase' && name !== 'log') throw new Error('Invalid progress kind');
      input.progress(name, context.getString(value).slice(0, 1000));
    });
    // The prelude is the engine's own code: it gets no slice limit and does not count against the script's budget.
    // On a busy host evaluating it alone can take longer than a slice, which would fail the script as interrupted.
    sliceDeadline = Infinity;
    const initialized = context.evalCode(PRELUDE);
    context.unwrapResult(initialized).dispose();
    const args = guest(() => context.evalCode(`JSON.parse(${JSON.stringify(JSON.stringify(input.args ?? null))})`));
    const argsHandle = context.unwrapResult(args);
    context.setProp(context.global, 'args', argsHandle);
    argsHandle.dispose();
    promise = context.unwrapResult(guest(() => context.evalCode(`(async () => { 'use strict';\n${input.source}\n})().then(value => JSON.stringify(value === undefined ? null : value))`, 'workflow.js')));
    for (;;) {
      input.signal.throwIfAborted();
      if (hostError) throw hostError;
      const jobs = guest(() => runtime.executePendingJobs(128));
      if (jobs.error) {
        let message;
        try { message = guest(() => context.dump(jobs.error!)); }
        finally { jobs.dispose(); }
        throw new Error(`Script execution failed: ${message?.message ?? String(message)}`);
      }
      jobCount += jobs.value;
      jobs.dispose();
      if (jobCount > JOBS_BASE + JOBS_PER_CALL * answered) throw new Error('Script job budget reached');
      const state = context.getPromiseState(promise);
      if (state.type === 'fulfilled') {
        try {
          if (pending) throw new Error('Script returned before all agent(), mailbox or work queue calls finished; await every call');
          if (context.typeof(state.value) !== 'string') throw new Error('Script result is not JSON serializable');
          const result = context.getString(state.value);
          if (!result || result.length > SCRIPT_MAX_TEXT) throw new Error('Script result exceeds size limit or is not JSON serializable');
          JSON.parse(result);
          return result;
        } finally { state.value.dispose(); }
      }
      if (state.type === 'rejected') {
        try {
          const error = guest(() => context.dump(state.error));
          throw new Error(`Script failed: ${error?.message ?? error}`);
        }
        finally { state.error.dispose(); }
      }
      await new Promise<void>(resolve => {
        wake = resolve;
        if (input.signal.aborted || runtime.hasPendingJob()) setImmediate(resolve);
      });
      wake = undefined;
    }
  } finally {
    disposed = true;
    input.signal.removeEventListener('abort', onAbort);
    for (const deferred of deferreds) deferred.dispose();
    promise?.dispose();
    context.dispose();
    runtime.dispose();
  }
}
