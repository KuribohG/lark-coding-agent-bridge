#!/usr/bin/env node
// Build giv, the daemon & multi-call CLI behind `isolation: "giv"` workflow workspaces (packages/giv),
// into bin/giv alongside the Tier-2 read-only `git` shim symlink at bin/giv-shim/git.
// Only Linux has it. A host without cargo, or one whose cargo cannot build it, gets no binary: the bridge then
// refuses that isolation with the reason and everything else works. GIV_BUILD=required makes a failed build
// fail this script, and GIV_BUILD=skip leaves the binary as it is.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { chmodSync, copyFileSync, existsSync, linkSync, lstatSync, mkdirSync, readdirSync, readFileSync, realpathSync, renameSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { homedir, tmpdir, userInfo } from 'node:os';
import { delimiter, dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('..', import.meta.url));
const crate = join(root, 'packages', 'giv');
const isWin = process.platform === 'win32';
const exeExt = isWin ? '.exe' : '';
const output = join(root, 'bin', `giv${exeExt}`);
const shimDir = join(root, 'bin', 'giv-shim');
const shimGit = join(shimDir, `git${exeExt}`);
const mode = process.env.GIV_BUILD ?? '';

if (process.platform !== 'linux' && process.platform !== 'win32') {
  console.log(`giv: skipped (${process.platform} is not served)`);
  process.exit(0);
}
if (mode === 'skip' || mode === '0') {
  console.log('giv: skipped (GIV_BUILD)');
  process.exit(0);
}

/** Every file the binary is built from, in a fixed order. */
function sources(dir, below = '') {
  return readdirSync(join(dir, below), { withFileTypes: true }).sort((a, b) => (a.name < b.name ? -1 : 1)).flatMap(entry => {
    const path = join(below, entry.name);
    return entry.isDirectory() ? sources(dir, path) : [path];
  });
}
const digest = createHash('sha256');
for (const path of ['Cargo.toml', 'Cargo.lock', ...sources(crate, 'src')]) digest.update(path + '\0').update(readFileSync(join(crate, path))).update('\0');
const userTag = isWin ? userInfo().username.replace(/[^a-zA-Z0-9_-]/g, '_') : String(userInfo().uid);
const tmpBase = join(tmpdir(), `lark-channel-bridge-giv-${userTag}`);
const target = process.env.CARGO_TARGET_DIR
  ?? join(tmpBase, digest.digest('hex').slice(0, 16));
const built = join(target, 'release', `giv${exeExt}`);

function ensurePrivateTmpDir(dir) {
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  if (isWin) return;
  const st = lstatSync(dir);
  if (!st.isDirectory() || st.isSymbolicLink() || st.uid !== userInfo().uid || (st.mode & 0o022)) {
    throw new Error(`${dir} is not a private directory owned by this user`);
  }
}

function install() {
  mkdirSync(dirname(output), { recursive: true });
  // Moved into place: a daemon that is running keeps the binary it was started from.
  copyFileSync(built, `${output}.${process.pid}`);
  if (!isWin) chmodSync(`${output}.${process.pid}`, 0o755);
  renameSync(`${output}.${process.pid}`, output);
  mkdirSync(shimDir, { recursive: true });
  const tmpShim = `${shimGit}.${process.pid}.${Date.now()}`;
  rmSync(tmpShim, { force: true });
  if (isWin) {
    try { linkSync(output, tmpShim); } catch { copyFileSync(output, tmpShim); }
  } else {
    symlinkSync('../giv', tmpShim);
  }
  renameSync(tmpShim, shimGit);
}
function unavailable(reason) {
  rmSync(output, { force: true });
  rmSync(shimGit, { force: true });
  console.warn(`giv: not built (${reason}); workspaces with isolation "giv" will be unavailable`);
  process.exit(mode === 'required' ? 1 : 0);
}

if (!process.env.CARGO_TARGET_DIR) {
  try { ensurePrivateTmpDir(tmpBase); } catch (error) { unavailable(error instanceof Error ? error.message : String(error)); }
  if (existsSync(join(target, 'built')) && existsSync(built)) {
    install();
    console.log(`giv: these sources were built before -> ${output}`);
    process.exit(0);
  }
}

function cargos() {
  const cargoBin = `cargo${exeExt}`;
  const onPath = (process.env.PATH ?? '').split(delimiter).filter(Boolean).map(dir => join(dir, cargoBin));
  const seen = new Set();
  return [process.env.CARGO, ...[...onPath, join(homedir(), '.cargo', 'bin', cargoBin)].filter(path => existsSync(path))].filter(cargo => {
    if (!cargo) return false;
    let real = cargo;
    try { real = realpathSync(cargo); } catch { /* a bare name in $CARGO is looked up when it is run */ }
    return !seen.has(real) && seen.add(real);
  });
}

const failed = [];
for (const cargo of cargos()) {
  const env = { ...process.env, CARGO_TARGET_DIR: target, CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS: 'fallback' };
  const cargoDir = dirname(cargo);
  if (cargoDir && cargoDir !== '.' && existsSync(join(cargoDir, `rustc${exeExt}`))) {
    env.PATH = `${cargoDir}${delimiter}${env.PATH ?? ''}`;
  }
  try {
    execFileSync(cargo, ['build', '--release', '--locked'], { cwd: crate, stdio: 'pipe', timeout: 3_600_000, maxBuffer: 64 * 1024 * 1024, env });
  } catch (error) {
    if (error?.code === 'ENOENT') continue;
    const stderr = String(error?.stderr ?? error).trim().split('\n').slice(-12).join('\n');
    console.warn(`giv: ${cargo} could not build it (it needs Rust 1.93 or later, and the crates of Cargo.lock)\n${stderr}`);
    failed.push(cargo);
    continue;
  }
  if (!existsSync(built)) unavailable(`${cargo} left no binary at ${built}`);
  install();
  if (!process.env.CARGO_TARGET_DIR) writeFileSync(join(target, 'built'), '');
  console.log(`giv: built with ${cargo} -> ${output}`);
  process.exit(0);
}
unavailable(failed.length ? `${failed.join(', ')} failed` : 'cargo was not found');
