import { readdirSync, readFileSync } from 'node:fs';
import { ChildProcess } from 'node:child_process';
import { spawnProcessSync } from './spawn';

export type ProcessTreeStrategy = 'posix-signals' | 'windows-taskkill';

export interface ProcessTreeController {
  readonly strategy: ProcessTreeStrategy;
  /** False until a native Job Object implementation can survive bridge death. */
  readonly ownsDescendantsAfterBridgeExit: boolean;
  terminate(child: ChildProcess, signal?: NodeJS.Signals): boolean;
}

export function getProcessTreeController(
  platform: NodeJS.Platform = process.platform,
): ProcessTreeController {
  if (platform === 'win32') {
    return {
      strategy: 'windows-taskkill',
      ownsDescendantsAfterBridgeExit: false,
      terminate: terminateWindowsTree,
    };
  }
  return {
    strategy: 'posix-signals',
    ownsDescendantsAfterBridgeExit: false,
    terminate: terminatePosixGroup,
  };
}

/** On Windows child.kill() can terminate only the cmd shim, leaving its agent alive. */
export function terminateChild(child: ChildProcess, signal: NodeJS.Signals = 'SIGTERM'): boolean {
  return getProcessTreeController().terminate(child, signal);
}

/**
 * Agents are spawned detached, as process-group leaders, so their MCP servers
 * and tool processes share the group and go down with them. A child in the
 * bridge's own group leads no group: kill(-pid) fails with ESRCH (a PID is not
 * reused while a group of that ID exists) and only the child is signalled.
 * Run-host proxies are not ChildProcess instances; their pid is the host's.
 */
function terminatePosixGroup(child: ChildProcess, signal: NodeJS.Signals = 'SIGTERM'): boolean {
  if (child instanceof ChildProcess && child.pid && child.exitCode === null && child.signalCode === null) {
    try {
      process.kill(-child.pid, signal);
      return true;
    } catch { /* not a group leader */ }
  }
  return child.kill(signal);
}

interface GroupMember { pid: number; parent: number; started: string }

/** A PID can be reused once its last group member exits. Remember live
 * members before TERM and require a matching birth time and group before
 * signalling a group whose leader the OS may already have reaped. */
export function captureAgentGroup(leader: number | undefined, parent: number | undefined) {
  if (process.platform === 'win32' || !leader || leader <= 1 || !parent) return;
  const group = groupMembers(leader);
  if (!group.some(member => member.pid === leader && member.parent === parent)) return;
  const tasks = group.filter(member => member.pid !== leader);
  if (!tasks.length) return;
  const started = new Map(tasks.map(task => [task.pid, task.started]));
  const hasSurvivor = () => groupMembers(leader, tasks).some(member => started.get(member.pid) === member.started);
  return {
    hasSurvivor,
    killSurvivors(): boolean {
      if (!hasSurvivor()) return false;
      try { process.kill(-leader, 'SIGKILL'); return true; }
      catch (error) {
        if ((error as NodeJS.ErrnoException).code !== 'ESRCH') throw error;
        return false;
      }
    },
  };
}

function groupMembers(leader: number, candidates?: GroupMember[]): GroupMember[] {
  const members: GroupMember[] = [];
  if (process.platform === 'linux') {
    let pids: number[];
    try { pids = candidates?.map(task => task.pid) ?? readdirSync('/proc').map(Number).filter(Number.isInteger); }
    catch { return []; }
    for (const pid of pids) {
      try {
        const stat = readFileSync(`/proc/${pid}/stat`, 'utf8');
        // comm may contain spaces and parentheses. Fields after it start at state (3).
        const fields = stat.slice(stat.lastIndexOf(') ') + 2).split(' ');
        if (fields[0] !== 'Z' && Number(fields[2]) === leader && Number(fields[3]) === leader && fields[19]) {
          members.push({ pid, parent: Number(fields[1]), started: fields[19] });
        }
      } catch { /* exited or inaccessible */ }
    }
  } else {
    const ps = spawnProcessSync('/bin/ps', ['-axo', 'pid=,ppid=,pgid=,stat=,lstart='],
      { timeout: 1000, env: { LC_ALL: 'C' }, encoding: 'utf8' });
    if (ps.status !== 0) return [];
    for (const line of ps.stdout.toString().split('\n')) {
      const [pid, parent, group, state, ...started] = line.trim().split(/\s+/);
      if (Number(group) === leader && !state?.startsWith('Z') && started.length) {
        members.push({ pid: Number(pid), parent: Number(parent), started: started.join(' ') });
      }
    }
  }
  return members;
}

function terminateWindowsTree(child: ChildProcess): boolean {
  if (!child.pid || child.exitCode !== null || child.signalCode !== null) return false;
  // Windows has no POSIX graceful signal here. Kill the tree before its root
  // exits, while taskkill can still discover descendants by their parent PID.
  const result = spawnProcessSync('taskkill.exe', ['/PID', String(child.pid), '/T', '/F'], {
    stdio: 'ignore', windowsHide: true, timeout: 5000,
  });
  return result.status === 0;
}
