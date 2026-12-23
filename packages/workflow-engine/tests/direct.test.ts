import { randomUUID } from 'node:crypto';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { callWorkflow, WorkflowRuntime, type WorkerRunSpec, type WorkflowRoot } from '../src';

const cleanup: Array<() => Promise<void>> = [];
afterEach(async () => { for (const close of cleanup.splice(0)) await close(); });

/** A worker that stays in its turn until told to finish, and records what the main agent sends into it. */
async function harness(canReceive = true) {
  const root: WorkflowRoot = { scopeId: 'chat', profile: 'embedded', agentKind: 'custom-agent', cwdRealpath: '/repo', policyFingerprint: 'policy', catalogBinding: 'main', modelSettings: {} };
  const workers: Array<{ spec: WorkerRunSpec; received: string[]; finish(text: string): void }> = [];
  const wakeMain = vi.fn(async () => {});
  const runtime = new WorkflowRuntime({ path: ':memory:', resolveRoot: async () => root, wakeMain,
    runner: { async start(spec) {
      await spec.validateBeforeRun();
      let finish!: (text: string) => void;
      const answer = new Promise<string>(resolve => { finish = resolve; });
      const worker = { spec, received: [] as string[], finish };
      workers.push(worker);
      return { runId: randomUUID(), result: answer.then(() => 'completed' as const), stop: async () => finish('stopped'), waitForExit: async () => true, stopReason: () => undefined,
        ...(canReceive ? { send: async (text: string) => { worker.received.push(text); return 'accepted' as const; } } : {}),
        async *events() {
          yield { type: 'session' as const, nativeSessionId: 'native-' + workers.length };
          yield { type: 'final_text' as const, text: await answer };
          yield { type: 'done' as const, normal: true };
        } };
    } } });
  await runtime.start(); cleanup.push(() => runtime.close());
  const main = runtime.bindMain(root.scopeId, 'start'); cleanup.push(async () => main.release());
  const state = () => runtime.kernel.state(root.scopeId)!;
  const call = (method: string, args: Record<string, unknown> = {}) => callWorkflow(method, args, main.env);
  await call('run_script', { operationId: randomUUID(), goal: 'talk', plan: 'One member and one one-off worker run side by side.',
    script: 'return await parallel([() => agent("fix the parser", {key:"turn", member:"fixer"}), () => agent("audit", {key:"audit"})]);' });
  await vi.waitFor(async () => { await runtime.tick(); expect(workers).toHaveLength(2); });
  const worker = (prompt: string) => workers.find(item => item.spec.prompt.includes(prompt))!;
  return { runtime, state, call, wakeMain, fixer: worker('fix the parser'), audit: worker('audit') };
}

describe('the main agent talking to a running worker', () => {
  async function notices() {
    const h = await harness();
    cleanup.unshift(async () => { h.fixer.finish('done'); h.audit.finish('done'); });
    return h;
  }

  async function reply(h: Awaited<ReturnType<typeof harness>>, text: string) {
    expect(await h.call('tell_worker', { target: 'fixer', text: 'progress?' })).toMatchObject({ status: 'accepted' });
    await callWorkflow('reply_main', { text }, h.fixer.spec.env);
  }

  function wake(h: Awaited<ReturnType<typeof harness>>) {
    const binding = h.runtime.bindMain('chat', 'continue');
    binding.release();
    const json = binding.instructions.split('<workflow_context source="bridge">\n')[1]!.split('\n</workflow_context>')[0]!;
    const summary = JSON.parse(json) as { events: { id: string }[] };
    expect(json.length).toBeLessThanOrEqual(40_000);
    expect(binding.eventIds).toEqual(summary.events.map(event => event.id));
    return binding.eventIds;
  }

  it('leaves a lost receipt pending when the next hand-in succeeds, until that reply itself is delivered', async () => {
    const h = await notices();
    const { kernel } = h.runtime;
    await reply(h, 'first');
    const first = h.state().events[0]!.id;
    kernel.markNotified('chat', [first], false);
    expect(kernel.hasWake('chat')).toBe(false);
    await reply(h, 'second');
    const second = h.state().events[1]!.id;
    expect(kernel.undelivered('chat').map(event => event.id)).toEqual([second]);
    kernel.markNotified('chat', [second], true);
    expect(h.state().events.map(event => event.acknowledged)).toEqual([false, true]);
    expect(await h.call('status')).toMatchObject({ events: [{ id: first, notified: true }] });
    kernel.markNotified('chat', [first], true);
    expect(h.state().events.every(event => event.acknowledged)).toBe(true);
  });

  it('confirms only the 32 replies in a wake and prioritizes older unsent replies over notified ones', async () => {
    const h = await notices();
    const { kernel } = h.runtime;
    for (let i = 0; i < 32; i++) await reply(h, 'progress ' + i);
    expect(wake(h)).toHaveLength(32);
    await reply(h, 'progress 32');
    const page = wake(h);
    expect(page).toHaveLength(32);
    const oldest = h.state().events[0]!.id;
    expect(page).not.toContain(oldest);
    kernel.markNotified('chat', page, false);
    expect(kernel.hasWake('chat')).toBe(true);
    expect(wake(h)).toContain(oldest);
    kernel.markNotified('chat', page, true);
    expect(kernel.undelivered('chat').map(event => event.id)).toEqual([oldest]);
    expect(wake(h)).toEqual([oldest]);
  });

  it('keeps replies omitted by the JSON character budget eligible for the next wake', async () => {
    const h = await notices();
    const { kernel } = h.runtime;
    for (let i = 0; i < 16; i++) await reply(h, 'progress ' + i + '\u0001'.repeat(590));
    const page = wake(h);
    expect(page.length).toBeGreaterThan(0);
    expect(page.length).toBeLessThan(16);
    kernel.markNotified('chat', page, true);
    const omitted = h.state().events.filter(event => !page.includes(event.id));
    expect(omitted.every(event => !event.acknowledged && !event.notified)).toBe(true);
    expect(kernel.hasWake('chat')).toBe(true);
    expect(wake(h)).toContain(omitted.at(-1)!.id);
    // Even one of these replies no longer fits alongside the new goal.
    await h.call('set_goal', { operationId: randomUUID(), workflowId: h.state().workflowId, text: '\u0001'.repeat(6000) });
    expect(wake(h)).toContain(omitted.at(-1)!.id);
  });

  it('delivers a message into the running turn, takes one reply and wakes the main agent with it', async () => {
    const h = await harness();
    const told = await h.call('tell_worker', { target: 'fixer', text: 'Skip the lexer, it is already fixed. Which file are you in?' }) as { status: string; worker: string; messageId: string };
    expect(told).toMatchObject({ status: 'accepted', worker: 'fixer' });
    expect(h.fixer.received).toHaveLength(1);
    expect(h.fixer.received[0]).toContain('Skip the lexer');
    expect(h.fixer.received[0]).toContain('reply_main');
    expect(h.audit.received).toEqual([]);

    await expect(callWorkflow('reply_main', { text: 'nobody asked' }, h.audit.spec.env)).rejects.toThrow('none is waiting');
    expect(await callWorkflow('reply_main', { text: 'In parser.rs, halfway through.' }, h.fixer.spec.env)).toMatchObject({ messageId: expect.any(String) });
    await expect(callWorkflow('reply_main', { text: 'and another thing' }, h.fixer.spec.env)).rejects.toThrow('none is waiting');

    expect(h.state().events).toMatchObject([{ kind: 'worker_reply', summary: expect.stringContaining('In parser.rs') }]);
    await h.runtime.tick();
    await vi.waitFor(() => expect(h.wakeMain).toHaveBeenCalledWith('chat'));
    expect(await h.call('worker_messages', { target: 'fixer' })).toMatchObject({ total: 2,
      messages: [{ from: 'main', worker: 'fixer', delivery: 'accepted', text: expect.stringContaining('Skip the lexer') }, { from: 'worker', text: 'In parser.rs, halfway through.' }] });

    // A one-off worker is addressed by its script key; the turn goes on and its answer is unaffected.
    expect(await h.call('tell_worker', { target: 'audit', text: 'Also check the lockfile.' })).toMatchObject({ status: 'accepted', worker: 'audit' });
    expect(h.audit.received[0]).toContain('lockfile');
    h.fixer.finish('parser fixed'); h.audit.finish('audited');
    await vi.waitFor(async () => { await h.runtime.tick(); expect(h.state().script?.status).toBe('result_ready'); });
    expect(await h.call('tell_worker', { target: 'fixer', text: 'too late' })).toMatchObject({ status: 'inactive', taskStatus: 'result_ready' });
    expect(await h.call('worker_messages')).toMatchObject({ total: 3 });
  });

  it('leaves the message for a member whose harness takes no input mid-turn, and reports a one-off worker it cannot reach', async () => {
    const h = await harness(false);
    // The member has a next turn to read a message in; the one-off worker has none.
    expect(await h.call('tell_worker', { target: 'fixer', text: 'hello, and tell @audit' })).toMatchObject({ status: 'left', worker: 'fixer' });
    // The words are in the member's messages, not on the board, and reach nobody else.
    expect(h.state().mailbox!.messages).toMatchObject([{ text: 'hello, and tell @audit', to: h.state().agents!.find(agent => agent.key === 'fixer')!.agentId }]);
    expect(h.state().board?.posts ?? []).toEqual([]);
    expect(await h.call('tell_worker', { target: 'audit', text: 'hello' })).toMatchObject({ status: 'unsupported', worker: 'audit' });
    await expect(h.call('tell_worker', { target: 'nobody', text: 'hello' })).rejects.toThrow('Unknown worker');
    await expect(h.call('tell_worker', { target: 'fixer', text: ' ' })).rejects.toThrow('empty');
    expect(await h.call('worker_messages')).toMatchObject({ total: 0 });
    h.fixer.finish('x'); h.audit.finish('y');
  });
});

describe('a lead talking to the members it leads', () => {
  /** A swarm whose members stay in their turns until the test ends them, and record what is put into them. */
  async function swarm(cannotReceive: string[] = [], maxTurns = 4) {
    const root: WorkflowRoot = { scopeId: 'chat', profile: 'embedded', agentKind: 'custom-agent', cwdRealpath: '/repo', policyFingerprint: 'policy', catalogBinding: 'main', modelSettings: {} };
    const turns: Array<{ name: string; spec: WorkerRunSpec; received: string[]; finish(): void }> = [];
    const runtime = new WorkflowRuntime({ path: ':memory:', resolveRoot: async () => root, wakeMain: async () => {},
      runner: { async start(spec) {
        await spec.validateBeforeRun();
        const name = spec.resume?.id ?? /You are member "([^"]+)"/.exec(spec.prompt)![1]!;
        let finish!: () => void;
        const done = new Promise<void>(resolve => { finish = resolve; });
        const turn = { name, spec, received: [] as string[], finish };
        turns.push(turn);
        return { runId: randomUUID(), result: done.then(() => 'completed' as const), stop: async () => finish(), waitForExit: async () => true, stopReason: () => undefined,
          ...(cannotReceive.includes(name) ? {} : { send: async (text: string) => { turn.received.push(text); return 'accepted' as const; } }),
          async *events() {
            yield { type: 'session' as const, nativeSessionId: name };
            await done;
            yield { type: 'final_text' as const, text: name + ' is done' };
            yield { type: 'done' as const, normal: true };
          } };
      } } });
    await runtime.start(); cleanup.push(() => runtime.close());
    const main = runtime.bindMain(root.scopeId, 'start'); cleanup.push(async () => main.release());
    await callWorkflow('run_script', { operationId: randomUUID(), goal: 'ship the parser', plan: 'A lead, the lead of one queue and three members.', maxConcurrent: 8, script: [
      'await enqueueWork({key:"q1", title:"Q1", input:1, queue:"q"});',
      'await enqueueWork({key:"p1", title:"P1", input:1, queue:"p"});',
      'await enqueueWork({key:"r1", title:"R1", input:1, queue:"r"});',
      `return await swarm("Build", {key:"tree", lead:{name:"lead"}, maxTurns:${maxTurns}, members:[{name:"ql", leads:"q"},{name:"w1", queue:"q"},{name:"o1", queue:"p"},{name:"idle", queue:"r"}]});`,
    ].join('\n') }, main.env);
    /** The turns of a member, the latest last. */
    const of = (name: string) => turns.filter(turn => turn.name === name);
    const state = () => runtime.kernel.state(root.scopeId)!;
    await vi.waitFor(async () => { await runtime.tick(); expect(new Set(turns.map(turn => turn.name))).toEqual(new Set(['lead', 'ql', 'w1', 'o1', 'idle'])); });
    return { runtime, state, of, cleanupTurns: () => { for (const turn of turns) turn.finish(); },
      main: (method: string, args: Record<string, unknown> = {}) => callWorkflow(method, args, main.env),
      as: (name: string, method: string, args: Record<string, unknown>) => callWorkflow(method, { operationId: randomUUID(), ...args }, of(name).at(-1)!.spec.env),
      /** Ends the member's running turn and waits until the engine has taken its result. */
      end: async (name: string) => {
        const turn = of(name).at(-1)!;
        turn.finish();
        await vi.waitFor(async () => { await runtime.tick(); expect(state().tasks.find(task => task.taskId === state().agents!.find(agent => agent.key === name)!.lastTurnId)?.status).toBe('result_ready'); });
      } };
  }

  it('puts its words into a running turn, as the swarm lead for any member and as the lead of a queue for that queue\'s members', async () => {
    const h = await swarm();
    const told = await h.as('lead', 'tell_worker', { operationId: 'redirect', target: 'w1', text: 'Stop: the parser moved to src/v2. Tell @o1 nothing.' }) as { messageId: string };
    expect(told).toMatchObject({ status: 'accepted', member: 'w1', messageId: expect.any(String) });
    const w1 = h.of('w1')[0]!;
    expect(w1.received).toHaveLength(1);
    expect(w1.received[0]).toMatch(/^\[Message from lead lead /);
    expect(w1.received[0]).toContain('the parser moved to src/v2');
    expect(w1.received[0]).toContain('lead, the lead of your swarm, sent this');
    expect(w1.received[0]).toContain('ask it with ask({to: "lead", text})');
    // A repeated call answers as the first one did, without speaking twice.
    expect(await h.as('lead', 'tell_worker', { operationId: 'redirect', target: 'w1', text: 'Stop: the parser moved to src/v2. Tell @o1 nothing.' })).toEqual(told);
    await expect(h.as('lead', 'tell_worker', { operationId: 'redirect', target: 'w1', text: 'something else' })).rejects.toThrow('conflict');
    expect(w1.received).toHaveLength(1);

    expect(await h.as('ql', 'tell_worker', { target: '@w1', text: 'Q1 also covers the lexer.' })).toMatchObject({ status: 'accepted', member: 'w1' });
    expect(w1.received[1]).toContain('ql, the lead of your queue, sent this');
    await expect(h.as('ql', 'tell_worker', { target: 'o1', text: 'x' })).rejects.toThrow('does not work under you');
    await expect(h.as('ql', 'tell_worker', { target: 'lead', text: 'x' })).rejects.toThrow('does not work under you');
    await expect(h.as('ql', 'staff_swarm', { add: ['extra'] })).rejects.toThrow('Only the lead of a swarm can manage it');
    await expect(h.as('ql', 'swarm_finish', { result: 'done' })).rejects.toThrow('Only the lead of a swarm can manage it');
    await expect(h.as('w1', 'submit_work', {})).rejects.toThrow('requires a member that runs in a managed worktree');
    await expect(h.as('w1', 'tell_worker', { target: 'o1', text: 'x' })).rejects.toThrow('for the lead of a running swarm and the leads of its queues');
    await expect(h.as('lead', 'tell_worker', { target: 'lead', text: 'x' })).rejects.toThrow('another member');
    await expect(h.as('lead', 'tell_worker', { target: 'nobody', text: 'x' })).rejects.toThrow('Unknown member');
    await expect(h.as('lead', 'tell_worker', { target: 'w1', text: ' ' })).rejects.toThrow('empty');
    expect(h.of('o1')[0]!.received).toEqual([]);
    expect(h.state().board?.posts.filter(post => !post.author) ?? []).toEqual([]);

    // The main agent reads what the leads said; a member that has to tell a lead something asks it, and does not use reply_main.
    expect(await h.main('worker_messages')).toMatchObject({ total: 2, messages: [
      { from: 'lead', by: 'lead', worker: 'w1', delivery: 'accepted', text: expect.stringContaining('src/v2') }, { from: 'lead', by: 'ql', worker: 'w1' }] });
    await expect(h.as('w1', 'reply_main', { text: 'understood' })).rejects.toThrow('none is waiting');
    h.cleanupTurns();
  });

  it('warns a lead when its message cannot enter the last turn and needs another wake-up', async () => {
    const h = await swarm(['idle'], 1);
    await h.end('idle');
    await h.as('lead', 'tell_worker', { target: 'idle', text: 'Review the change' });
    await vi.waitFor(async () => { await h.runtime.tick(); expect(h.of('idle')).toHaveLength(2); });
    const input = { operationId: 'more', target: 'idle', text: 'Also review the tests' };
    const saved = await h.as('lead', 'tell_worker', input);
    expect(saved).toMatchObject({ status: 'left', member: 'idle', hint: expect.stringContaining('maxTurns') });
    expect(await h.as('lead', 'tell_worker', input)).toEqual(saved);
    expect(h.state().mailbox!.messages.filter(message => message.text === input.text)).toHaveLength(1);
    h.cleanupTurns();
  });

  it('leaves its words for a member that is not in a turn or cannot take them, which wakes the member', async () => {
    const h = await swarm(['o1']);
    await h.end('idle');
    expect(await h.as('lead', 'tell_worker', { target: 'idle', text: 'Review what w1 lands, and ignore @o1.' })).toMatchObject({ status: 'left', member: 'idle' });
    const id = (name: string) => h.state().agents!.find(agent => agent.key === name)!.agentId;
    // The words were for one member: they are in its messages, from the lead, and the @name in them reaches nobody.
    expect(h.state().mailbox!.messages.at(-1)).toMatchObject({ from: id('lead'), to: id('idle'), text: 'Review what w1 lands, and ignore @o1.' });
    expect(h.state().board!.posts.filter(post => post.from === id('lead'))).toEqual([]);
    await vi.waitFor(async () => { await h.runtime.tick(); expect(h.of('idle')).toHaveLength(2); });
    expect(h.of('idle')[0]!.received).toEqual([]);

    // A member in a turn whose harness takes no input mid-turn reads the message at its next turn.
    expect(await h.as('lead', 'tell_worker', { target: 'o1', text: 'P1 is cancelled.' })).toMatchObject({ status: 'left', member: 'o1' });
    expect(await h.main('worker_messages')).toMatchObject({ total: 0 });

    // So does the main agent's message; a member that was retired has no turn to come, and the sender is told.
    await h.end('idle');
    expect(await h.main('tell_worker', { target: 'idle', text: 'Also check the lockfile.' })).toMatchObject({ status: 'left', worker: 'idle' });
    await vi.waitFor(async () => { await h.runtime.tick(); expect(h.of('idle')).toHaveLength(3); });
    await h.as('lead', 'staff_swarm', { retire: ['idle'] });
    await h.end('idle');
    expect(await h.as('lead', 'tell_worker', { target: 'idle', text: 'One more thing.' })).toMatchObject({ status: 'inactive', member: 'idle' });
    expect(await h.main('tell_worker', { target: 'idle', text: 'One more thing.' })).toMatchObject({ status: 'inactive', worker: 'idle' });
    h.cleanupTurns();
  });
});
