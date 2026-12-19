import { membership } from './swarm-membership';
import { askSituations } from './asks';
import { answersFor, leadsAbove, plannedBy, quoted } from './swarm';
import { canRevive, canTakeTurn, coordinates, isStaffed } from './swarm-member';
import { inspectSwarms, type Survey } from './swarm-demand';
import { holderOf, IDLE_DEFER_MINUTES, openTodos, type Situation, todosOf, todoView } from './todos';
import type { Immutable, WorkflowTodo, WorkflowView } from './types';
import { SPIN_CLAIMS } from './limits';
import { submittedWork } from './work-queue';
import { availableWork, deadDependency, itemsByKey, type QueueStanding, waitsOn, type ItemView } from './work-selection';

const MIN = 60_000;
/**
 * A queue is dry when this share of its members, one at least, is idle while it has nothing to claim. Work in a large
 * swarm is done faster than a lead that is woken every few minutes hands it out, and the counts of a status read the
 * same whether the pending items can be claimed or wait on something.
 */
const DRY_SHARE = 0.25;
/** A dependency that was cancelled or failed is reported once it has stayed so this long: whoever ended it may be about to replace it. */
const DEAD_AFTER_MS = 10 * MIN;
/** An item set aside, and a gate nobody has declared met, come back to whoever answers for them after this long. */
const ASIDE_REVIEW_MS = 60 * MIN;
const GATE_REVIEW_MS = 60 * MIN;
/** Items a to-do that covers several names; it counts the rest. */
const ITEMS_SHOWN = 6;

/** Why the pending items of a queue that has nothing to claim are not handed out, for whoever is told that it is dry. */
function blockedFacts(standing: QueueStanding): { en: string; zh: string } | undefined {
  const { blocked, onHold, heldReady, stuck, gates } = standing;
  if (!blocked && !gates) return undefined;
  const en = [...(onHold ? [`${onHold} set aside` + (heldReady ? `, ${heldReady} of them with nothing else in the way` : '')] : []),
    ...(stuck ? [`${stuck} waiting on an item that was cancelled or failed`] : []), ...(gates ? [`${gates} gates not settled`] : [])];
  const zh = [...(onHold ? [`${onHold} 项被搁置` + (heldReady ? `，其中 ${heldReady} 项除搁置外已无阻碍` : '')] : []),
    ...(stuck ? [`${stuck} 项等的依赖已撤销或失败`] : []), ...(gates ? [`${gates} 个条件项未达成`] : [])];
  return { en: `${blocked} pending items cannot be claimed` + (en.length ? ': ' + en.join('; ') + '; the rest wait' : ': they wait') + ' on other items, resources or attempts, or are kept for one member',
    zh: `${blocked} 项待领但领不了` + (zh.length ? '：' + zh.join('；') + '；其余' : '：') + '在等其他工作项、资源、尝试次数，或指定给了某个成员' };
}

/** Who answers for something that `name` answers for first: that member, those above it, then the main agent. */
const chainOf = (state: WorkflowView, name: string | undefined) => name === undefined || name === 'main' ? ['main'] : [name, ...leadsAbove(state, name), 'main'];

const more = (count: number) => count > ITEMS_SHOWN ? `, and ${count - ITEMS_SHOWN} more (work_status lists them)` : '';
const moreZh = (count: number) => count > ITEMS_SHOWN ? ` 等 ${count} 项` : '';
const plural = (count: number, one: string, many = one + 's') => `${count} ${count === 1 ? one : many}`;
const brief = (text: string | undefined, max = 120) => (text ?? '').replace(/\s+/g, ' ').trim().slice(0, max);

/**
 * The situations that hold now, by subject. Each of the functions below answers one question from the state as it
 * is: which situations of its kind hold, and who answers for each. None keeps anything; who was told, when it goes
 * up and when it is over is the same for all of them (todos.ts).
 */
export function situations(state: WorkflowView, surveys: readonly Survey[], now: number): Map<string, Situation> {
  const found: Array<Situation & { swarm?: string }> = [...askSituations(state, now)];
  for (const each of surveys) found.push(...dry(state, each), ...stopped(state, each), ...unstaffed(state, each));
  for (const job of state.workQueue?.items ?? []) {
    if (!job.gap || job.withdrawn || job.supersededBy || !['pending', 'claimed'].includes(job.status)) continue;
    const name = job.queue ?? 'default';
    if (job.gap.revision !== (state.workQueue?.teamRevisions?.[name] ?? 0)) continue;
    const group = surveys.find(each => each.queues.includes(name))?.swarm;
    if (!group) continue;
    const lead = answersFor(group, name);
    found.push({ swarm: group.id, subject: `gap:${job.id}:${job.gap.revision}`, kind: 'capability',
      chain: lead && isStaffed(lead) ? [lead.name, 'main'] : ['main'],
      en: `No worker in queue "${name}" declares ${job.requiresCapability} for "${job.key}".`,
      act: 'Add a qualified worker with staff_swarm or revise the work.',
      zh: `队列 ${name} 中没有成员声明具备任务 ${job.key} 需要的能力 ${job.requiresCapability}。请补人或调整任务。` });
  }
  found.push(...waits(state, surveys, now));
  // A swarm that has gone idle is told to its lead only when nobody else is on the hook for something in it.
  const table = new Map((state.todos?.open ?? []).map(todo => [todo.subject, todo]));
  for (const each of surveys) {
    const hooked = found.some(situation => situation.swarm === each.swarm.id && situation.kind !== 'ask' && !table.get(situation.subject)?.deferred);
    found.push(...idle(state, each, hooked, table));
  }
  return new Map(found.map(({ swarm: _swarm, ...situation }) => [situation.subject, situation]));
}

/** The situations as they stand, outside a scheduling pass: for what a member reads of its own to-dos, and for the status. */
function currentSituations(state: WorkflowView, now: number): Map<string, Situation> {
  return situations(state, inspectSwarms(state, now).surveys, now);
}

/**
 * A queue whose members have run out of work while it has nothing they can claim. Its lead decides: add what the goal
 * still lacks, or say that there is nothing for now. A swarm without a lead is fed by its script, which is not told.
 */
function dry(state: WorkflowView, { swarm, queues, work, busy, turnsLeft }: Survey): Array<Situation & { swarm: string }> {
  if (swarm.finish || !swarm.lead) return [];
  return queues.flatMap(name => {
    const answers = answersFor(swarm, name);
    const consumers = swarm.members.filter(member => member.queue === name && isStaffed(member) && turnsLeft(member));
    const idle = consumers.filter(member => !busy(member)).length;
    if (!answers || !isStaffed(answers) || (work.get(name)?.slots ?? 1) > 0 || idle < Math.max(1, Math.ceil(consumers.length * DRY_SHARE))) return [];
    const blocked = blockedFacts(work.get(name)!.standing());
    return [{ swarm: swarm.id, subject: `dry:${swarm.id}:${name}`, kind: 'dry' as const, chain: chainOf(state, answers.name),
      en: `Queue "${name}" has run dry: ${idle} of its ${consumers.length} members are idle and it has no item they can claim${blocked ? ` (${blocked.en})` : ''}.`,
      act: 'ask what the goal still lacks that these members could work on, a step you know or a question whose answer would change the plan, and add that with enqueue_work. '
        + `If there is nothing, do not make any up: defer_todo says that the queue has no work for now (you are asked again after ${IDLE_DEFER_MINUTES} minutes, or after the minutes you give)`
        + (answers.name === swarm.lead ? ', and staff_swarm({move, queue}) puts its idle members where there is more work than members. When the goal is met or cannot progress, reassess the latest tip and end the swarm with swarm_finish and its sweep instead.'
          : `; say so in your status, which @${swarm.lead} reads and which can move the members.`),
      zh: `swarm "${swarm.key}" 的队列 ${name} 断粮：${consumers.length} 名成员中 ${idle} 名空闲，没有可领工作项` + (blocked ? `（${blocked.zh}）` : '')
        + '。有推进目标的工作就用 enqueue_work 补充；没有就不必凑：用 staff_swarm 的 move 把成员挪到有活的队列，或用 defer_todo 说明该队列暂无工作（不写 minutes 则 ' + IDLE_DEFER_MINUTES + ' 分钟后再问）。' }];
  });
}

/** A member that failed and has stopped, after the retry the engine gives it. Whoever can replace it answers for it. */
function stopped(state: WorkflowView, { swarm }: Survey): Array<Situation & { swarm: string }> {
  if (swarm.finish) return [];
  const lead = swarm.members.find(member => member.name === swarm.lead && isStaffed(member));
  const { tickets } = membership(swarm);
  return swarm.members.filter(member => member.stopped === 'failed' && (!member.failure || tickets.includes(member))).map(member => {
    if (member.failure) return {
      swarm: swarm.id, subject: `vacancy:${swarm.id}:${member.name}`, kind: 'member' as const, chain: lead ? [lead.name, 'main'] : ['main'],
      en: `Worker ${member.name} permanently failed. Its resources remain locked until the old execution stops.`,
      act: `Use staff_swarm with add and predecessor "${member.name}" to fill the vacancy.`,
      zh: `成员 ${member.name} 永久失效。用 staff_swarm 的 add 和 predecessor 补人。旧执行停止后才能释放资源。`,
    };
    const recoverable = canRevive(state, member);
    const what = member.name === swarm.lead ? ' (the lead)' : member.leads?.length ? ` (lead of ${quoted(member.leads)})` : member.queue ? ` of queue "${member.queue}"` : '';
    return { swarm: swarm.id, subject: `member:${swarm.id}:${member.name}`, kind: 'member' as const, chain: lead && lead !== member ? [lead.name, 'main'] : ['main'],
      en: `Member "${member.name}"${what} failed and has stopped: ${brief(member.detail, 300)}. An item it had claimed is back in its queue.`
        + (!member.cleaned && member.renewed ? ' The engine had already given it a new session, which failed before it finished a turn: look at what fills or breaks a session at once before you replace it again.' : ''),
      act: member.cleaned ? 'The worktree was cleaned. Use staff_swarm to add a replacement under a new name if the work is still needed.'
        : !recoverable ? 'The original turn is missing. Use staff_swarm to replace the session or add a new member.'
        : `staff_swarm({revive: ["${member.name}"]}) lets it retry its last turn in the session it had, replace gives it a new session under its name when the session is what fails, add brings another member, and retire gives it up when the work does not need it.`,
      zh: `swarm "${swarm.key}" 的成员 ${member.name}${member.name === swarm.lead ? '（lead）' : ''} 失败并已停止${recoverable ? '（已自动重试一次）' : ''}：${brief(member.detail, 200)}。`
        + (!member.cleaned && member.renewed ? '引擎已自动给它换过一次新会话，新会话没完成一轮就又失败；再 replace 之前先查清是什么一上来就撑满或弄坏会话。' : '')
        + (member.cleaned ? '工作区已清理。如仍需人手，用 staff_swarm 的 add 以新名字补人。'
          : !recoverable ? '原任务缺失。用 staff_swarm 的 replace 换会话，或用 add 补人。'
          : 'staff_swarm 的 revive 让它在原会话重试，replace 给它换新会话（原会话本身有问题时），add 补人，retire 表示不再需要它。') };
  });
}

/** A queue that has work to claim and no member left that could be woken for it. Without a lead the swarm ends instead (see `schedule`). */
function unstaffed(state: WorkflowView, { swarm, activity, work }: Survey): Array<Situation & { swarm: string }> {
  const lead = swarm.members.find(member => member.name === swarm.lead && isStaffed(member));
  if (swarm.finish || !lead) return [];
  const names = [...new Set(swarm.members.flatMap(member => member.queue ? [member.queue] : []))];
  return names.flatMap(name => {
    if (swarm.members.some(member => member.queue === name && canTakeTurn(activity(member)))) return [];
    const open = work.get(name)?.claimable ?? availableWork(state, name).length;
    if (!open) return [];
    return [{ swarm: swarm.id, subject: `unstaffed:${swarm.id}:${name}`, kind: 'unstaffed' as const, chain: [lead.name, 'main'],
      en: `Queue "${name}" has ${plural(open, 'item')} to claim and no member left to take ${open > 1 ? 'them' : 'it'}: its members have stopped or used their wake-ups.`,
      act: 'staff_swarm adds members to the queue (add, queue), moves members to it (move), revives failed ones or gives everyone more wake-ups (maxTurns); cancel what is no longer wanted.',
      zh: `swarm "${swarm.key}" 的队列 ${name} 有 ${open} 项可领，但已没有能被唤醒的成员（已停止或唤醒次数用完）。用 staff_swarm 的 add/move 补人、revive 重试失败成员或提高 maxTurns；不再需要的工作项用 update_work 撤销。` }];
  });
}

/**
 * A swarm in which no member has anything to do and nobody is asked to decide anything. With a lead it is the lead's
 * to say whether the goal is met; it does not end by going quiet. Once told, it stands while the lead looks into it.
 */
function idle(state: WorkflowView, { swarm, queues, busy, stirring }: Survey, hooked: boolean, table: ReadonlyMap<string, Immutable<WorkflowTodo>>): Situation[] {
  const lead = swarm.members.find(member => member.name === swarm.lead && isStaffed(member));
  if (swarm.finish || !lead || hooked) return [];
  // What members handed to the landing queue is still being worked on, by the queue.
  if (submittedWork(state, queues)) return [];
  const subject = `idle:${swarm.id}`;
  if (swarm.members.some(member => !coordinates(swarm, member) && stirring(member))) return [];
  if (!table.has(subject) && swarm.members.some(member => coordinates(swarm, member) && (busy(member) || !member.taskId))) return [];
  return [{ subject, kind: 'idle', chain: [lead.name, 'main'],
    en: 'Nobody in the swarm has anything to do: every member is idle, nothing can be claimed and nothing waits to be decided.',
    act: 'check the goal against evidence and the latest landing tip. If it is met or cannot progress, call swarm_finish with a sweep of the areas/opportunities checked and say which and what remains. If it is not met, the plan so far did not reach it: '
      + 'find what is missing, what would have to be known and what has not been tried, and hand that out with enqueue_work. To wait for something outside the workflow, defer_todo with minutes and say what you wait for; without minutes you are asked again after ' + IDLE_DEFER_MINUTES + '.',
    zh: `swarm "${swarm.key}" 停滞：全体成员空闲，没有可领的工作，也没有待裁决的事，lead 既未分派工作也未调用 swarm_finish。swarm 仍在运行并等待：`
      + '用 ask 让 lead 说明或继续、enqueue_work 补充工作，或 staff_swarm 加人、提高 maxTurns；确认无事可做再取消。' }];
}

/**
 * What keeps pending items from being handed out and will not pass by itself: an item set aside that nothing else
 * holds back, a dependency that will never be completed, a gate nobody has declared met, an item that goes round
 * without moving. Each is whoever planned it's to decide, and one to-do covers all the items of a kind one member
 * answers for, so a plan that left twenty items behind is one line to read and not twenty.
 */
function waits(state: WorkflowView, surveys: readonly Survey[], now: number): Array<Situation & { swarm?: string }> {
  const items = state.workQueue?.items ?? [];
  if (!items.some(item => item.status === 'pending' && (item.hold || item.gate || item.dependsOn?.length) || item.idleClaims)) return [];
  const find = itemsByKey(state);
  const swarms = surveys.map(each => each.swarm);
  const planners = new Map<string, { name: string; swarm?: string }>();
  /** Who answers for an item: the lead that planned it while that lead runs, the main agent otherwise. */
  const planner = (item: ItemView) => {
    const key = `${item.by ?? ''}\n${item.queue ?? 'default'}`;
    let found = planners.get(key);
    if (!found) {
      const queue = item.queue ?? 'default';
      const swarm = swarms.find(each => !each.finish && each.members.some(member => isStaffed(member) && (member.queue === queue || member.leads?.includes(queue) || member.name === item.by)));
      const to = swarm && plannedBy(swarm, item);
      planners.set(key, found = { name: to && isStaffed(to) ? to.name : 'main', ...(swarm ? { swarm: swarm.id } : {}) });
    }
    return found;
  };
  // A swarm in which no member that does the work is at it: what its items wait for is all that is left to happen.
  const quiet = new Set(surveys.filter(each => !each.swarm.members.some(member => !coordinates(each.swarm, member) && each.stirring(member))).map(each => each.swarm.id));
  type Group<T> = Map<string, { swarm?: string; entries: Array<T & { at: number }> }>;
  const add = <T>(group: Group<T>, owner: { name: string; swarm?: string }, entry: T & { at: number }) => {
    const list = group.get(owner.name) ?? { ...(owner.swarm ? { swarm: owner.swarm } : {}), entries: [] };
    list.entries.push(entry);
    group.set(owner.name, list);
  };
  const aside: Group<{ item: ItemView }> = new Map();
  const dead: Group<{ item: ItemView; on: string; how: string }> = new Map();
  const spin: Group<{ item: ItemView }> = new Map();
  const waiting = new Map<string, number>();
  for (const item of items) {
    if ((item.idleClaims ?? 0) >= SPIN_CLAIMS && (item.status === 'pending' || item.status === 'claimed')) add(spin, planner(item), { item, at: item.updatedAt });
    if (item.status !== 'pending') continue;
    const open = item.dependsOn?.length ? waitsOn(state, item, find) : [];
    const gone = deadDependency(open);
    if (gone) {
      const dependency = find(gone.key);
      const at = (dependency?.updatedAt ?? item.updatedAt) + DEAD_AFTER_MS;
      if (now >= at) add(dead, planner(item), { item, on: gone.key, how: gone.status + (dependency?.error ? ': ' + brief(dependency.error, 100) : ''), at });
      continue;
    }
    for (const entry of open) if (find(entry.key)?.gate) waiting.set(entry.key, (waiting.get(entry.key) ?? 0) + 1);
    if (item.gate || !item.hold || open.length) continue;
    // Set aside and nothing else in the way: whoever set it aside is asked once what it waited on is done, or it has stayed aside this long.
    const done = Math.max(0, ...(item.dependsOn ?? []).map(key => find(key)?.updatedAt ?? 0).filter(at => at > (item.held?.at ?? Infinity)));
    const at = done || (item.held?.at ?? item.updatedAt) + ASIDE_REVIEW_MS;
    if (now < at) continue;
    const by = item.held?.by;
    const setter = by === 'main' ? { name: 'main', ...(planner(item).swarm ? { swarm: planner(item).swarm } : {}) }
      : by !== undefined && swarms.some(each => each.members.some(member => member.name === by && isStaffed(member) && coordinates(each, member))) ? { name: by, ...(planner(item).swarm ? { swarm: planner(item).swarm } : {}) } : planner(item);
    add(aside, setter, { item, at });
  }
  const gates: Group<{ item: ItemView; waiters: number }> = new Map();
  for (const [key, waiters] of waiting) {
    const gate = find(key);
    if (!gate || gate.status !== 'pending') continue;
    const owner = planner(gate);
    const at = gate.createdAt + GATE_REVIEW_MS;
    // The time a to-do is counted from must not move from pass to pass: whoever holds it would be told anew each time.
    if (now >= at || owner.swarm !== undefined && quiet.has(owner.swarm)) add(gates, owner, { item: gate, waiters, at: now >= at ? at : gate.createdAt });
  }
  const found: Array<Situation & { swarm?: string }> = [];
  const push = <T>(kind: Situation['kind'], group: Group<T>, text: (entries: Array<T & { at: number }>) => Pick<Situation, 'en' | 'act' | 'zh'>) => {
    for (const [owner, { swarm, entries }] of group) {
      found.push({ ...(swarm ? { swarm } : {}), subject: `${kind}:${owner}`, kind, chain: chainOf(state, owner),
        since: Math.min(...entries.map(entry => entry.at)), fresh: Math.max(...entries.map(entry => entry.at)), ...text(entries) });
    }
  };
  const who = (by: string | undefined) => by === undefined ? '' : by === 'main' ? ' by the main agent' : ` by ${by}`;
  push('aside', aside, entries => ({
    en: `${plural(entries.length, 'item')} set aside ${entries.length > 1 ? 'have' : 'has'} nothing else in the way, and only the hold keeps ${entries.length > 1 ? 'them' : 'it'} from being handed out: `
      + entries.slice(0, ITEMS_SHOWN).map(({ item }) => `"${item.key}" (queue ${item.queue ?? 'default'}, set aside${who(item.held?.by)}${item.held?.by === undefined ? '' : ` ${Math.round((now - item.held.at) / MIN)} min ago`}: ${brief(item.held?.reason) || 'no reason recorded'})`).join('; ') + more(entries.length) + '.',
    act: 'decide each: update_work({key, hold: false}) returns it to the queue; cancel: true or supersededBy withdraws what is no longer wanted. '
      + 'An item that still waits for something names that in dependsOn (an item, or a gate) and has its hold lifted. What the main agent set aside is returned by you only when its reason is plainly over. defer_todo keeps them aside for now.',
    zh: `${entries.length} 个被搁置的工作项除搁置外已无阻碍：${entries.slice(0, ITEMS_SHOWN).map(({ item }) => `"${item.key}"（${brief(item.held?.reason, 60) || '未记原因'}）`).join('、')}${moreZh(entries.length)}。`
      + '逐项处理：update_work 的 hold:false 放回队列，cancel 或 supersededBy 撤销；还要等别的事就写进 dependsOn（工作项或条件项）再解除搁置；继续搁置用 defer_todo 说明。',
  }));
  push('dead', dead, entries => ({
    en: `${plural(entries.length, 'item')} wait${entries.length > 1 ? '' : 's'} on an item that was cancelled or has failed for good, and will not be handed out as things stand: `
      + entries.slice(0, ITEMS_SHOWN).map(({ item, on, how }) => `"${item.key}" (queue ${item.queue ?? 'default'}) waits on "${on}" (${how})`).join('; ') + more(entries.length) + '.',
    act: 'for each, one of: update_work({key: <the dependency>, supersededBy: <the item that took its place>}) moves everything that waited on it (enqueue_work with supersedes adds the replacement and does the same); '
      + 'retry_work gives a failed dependency more attempts; update_work({key, dependsOn}) changes what the item waits on; update_work({key, cancel: true, reason}) withdraws it.',
    zh: `${entries.length} 个工作项等的依赖已撤销或最终失败，照现在的样子不会被领取：${entries.slice(0, ITEMS_SHOWN).map(({ item, on }) => `"${item.key}" 等 "${on}"`).join('、')}${moreZh(entries.length)}。`
      + '逐项处理：update_work 给依赖写 supersededBy（等它的项改等替代项），retry_work 重试失败的依赖，update_work 改该项的 dependsOn，或撤销该项。',
  }));
  push('gate', gates, entries => ({
    en: `${plural(entries.length, 'gate')} nobody has declared met keep${entries.length > 1 ? '' : 's'} work from being handed out: `
      + entries.slice(0, ITEMS_SHOWN).map(({ item, waiters }) => `"${item.key}" (${plural(waiters, 'item')} wait${waiters > 1 ? '' : 's'}, added ${Math.round((now - item.createdAt) / MIN)} min ago: ${brief(item.title, 80)})`).join('; ') + more(entries.length) + '.',
    act: 'settle_work({key, result}) declares a gate met once what it stands for has happened, and what waits on it is handed out; update_work({key, cancel: true, reason}) withdraws one that will not be met, after which what waited on it needs a new dependsOn. '
      + 'If it is still to come, defer_todo with minutes.',
    zh: `${entries.length} 个条件项尚未宣布达成，挡着后面的工作：${entries.slice(0, ITEMS_SHOWN).map(({ item, waiters }) => `"${item.key}"（${waiters} 项在等）`).join('、')}${moreZh(entries.length)}。`
      + '条件已达成就用 settle_work({key,result}) 宣布，等它的项随即放行；不会达成就用 update_work 撤销它并给等它的项改 dependsOn；还要等就用 defer_todo 写明分钟数。',
  }));
  push('spin', spin, entries => ({
    en: `${plural(entries.length, 'item')} keep${entries.length > 1 ? '' : 's'} coming back without moving: `
      + entries.slice(0, ITEMS_SHOWN).map(({ item }) => `"${item.key}" (queue ${item.queue ?? 'default'}) was taken ${item.idleClaims} times in a row and came back each time with no progress saved and no failure reported${item.error ? ` (last: ${brief(item.error, 100)})` : ''}`).join('; ') + more(entries.length) + '.',
    act: 'read why with work_status({key}), then make the item one that can be done: amend it (update_work with title, input), split it, name what it waits for in dependsOn, give it to one member (assignee) or cancel it.',
    zh: `${entries.length} 个工作项被反复领取又原样交回，没有进展也没有报告失败：${entries.slice(0, ITEMS_SHOWN).map(({ item }) => `"${item.key}"（连续 ${item.idleClaims} 次）`).join('、')}${moreZh(entries.length)}。`
      + '用 work_status 看原因，然后修订（update_work 改 title/input）、拆分、写明 dependsOn、指定成员或撤销。',
  }));
  return found;
}

/** What waits on a member now and what it has deferred, as read_context shows it between briefs. */
export function memberTodos(state: WorkflowView, name: string, now: number): { todos: unknown[]; deferred?: unknown[] } {
  const holds = currentSituations(state, now);
  const current = todosOf(state, name, holds, now);
  const deferred = (state.todos?.open ?? []).filter(todo => holderOf(todo) === name && todo.deferred && todo.goneAt === undefined && holds.has(todo.subject)
    && !current.some(found => found.todo === todo));
  return { todos: current.map(({ todo, situation }) => todoView(todo, situation, now, false, name)),
    ...(deferred.length ? { deferred: deferred.map(todo => todoView(todo, holds.get(todo.subject), now)) } : {}) };
}

/** How many to-dos a status lists; `moreTodos` counts the rest, which are the newest of those the main agent does not hold. */
const TODOS_IN_STATUS = 40;

/** Every to-do someone was told of, for the main agent's status. */
export function workflowTodos(state: WorkflowView, now: number, surveys: readonly Survey[] = inspectSwarms(state, now).surveys): { todos: unknown[]; moreTodos?: number } {
  const all = openTodos(state, situations(state, surveys, now), now);
  return { todos: all.slice(0, TODOS_IN_STATUS), ...(all.length > TODOS_IN_STATUS ? { moreTodos: all.length - TODOS_IN_STATUS } : {}) };
}
