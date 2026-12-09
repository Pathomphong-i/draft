---
name: draft-vcs
description: Operational guide, hardened security protocol, and multi-agent concurrency workflow for Draft ('draft' / 'dft'), the parallel version control system designed for AI agent swarms and human-agent collaboration.
---

# Draft (`draft` / `dft`) Multi-Agent VCS Skill

## 1. Conceptual Model: From Git 1D to Draft Multiverse

Traditional Git enforces a **single universe, single timeline**:
- Only one branch can be checked out at a time in a working tree.
- If multiple AI agents work concurrently, they overwrite `HEAD`, collide on files, corrupt uncommitted work, and block each other.

**Draft (`draft` / `dft`)** is built for **Parallel Swarm Concurrency** with hardened OS, memory, and disk safety:
- **Dimensions (`dft dimension`)**: Isolated parallel workspaces existing simultaneously. Each dimension is an independent working tree with its own index and `HEAD`, powered by OS-native Copy-on-Write (macOS APFS `clonefile` / Linux `ioctl(FICLONE)`) with safe parallel-copy fallback (never unsafe mutable hardlinks) and `DaftIgnore` pruning, sharing a lock-free SHA-256 Content-Addressable Object Store (`.dft/objects/`) verified on every read.
- **Radar (`dft radar`)**: Cross-dimensional awareness showing which files are being modified by other agents across all dimensions in real time, backed by stat-cache fast paths and bounded event channels.
- **Foresee (`dft foresee`) & Overlap (`dft overlap`)**: Predictive conflict detection that simulates 3-way merges in memory *before* merging by analyzing overlapping line hunks and binary collisions.
- **Territory (`dft claim`, `dft fence`)**: Advisory file leases and hard modification barriers (enforced on changed paths with lexical path normalization and polynomial-time glob matching).
- **Entanglement (`dft entangle`)**: Continuous bi-directional file synchronization with cycle suppression, symlink escape guards, and conflict-loop protection.
- **Cronos (`dft cronos`)**: Background daemon providing idempotent 3-way convergence with real WAL rollback, PID-verified lock liveness, and rotated logs.
- **Convergence (`dft converge`, `dft collapse`, `dft cascade`, `dft splice`, `dft weave`)**: Lock-ordered multi-dimension reconciliation engines using true 3-way LCA merges and Kahn's topological replay.
- **Agent Fleet (`dft agent`)**: Locked worker registry with Maildir-style per-agent mailboxes, per-agent broadcast read isolation, and stale-agent/message pruning.

---

## 2. Standard Autonomous Agent Protocol

Every AI agent working on a Draft repository **MUST** follow this 8-step lifecycle:

```
┌─────────────────────────────────────────────────────────────────┐
│ 1. Register:    dft agent register agent-alpha --type ai        │
│ 2. Dimension:   dft dimension create agent-alpha-task-1         │
│ 3. Radar:       dft radar --hot                                 │
│ 4. Claim:       dft claim src/core/engine.rs                    │
│ 5. Code & Save: dft add . && dft commit -m "feat: ..."          │
│ 6. Foresee:     dft foresee agent-alpha-task-1 mainline         │
│ 7. Converge:    dft converge agent-alpha-task-1 --into mainline │
│ 8. Yield:       dft yield src/core/engine.rs                    │
└─────────────────────────────────────────────────────────────────┘
```

> **Naming Rules (Strictly Enforced for OS Safety):**
> - **Dimension names** and **agent IDs** MUST be single-segment identifiers matching `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$` (use hyphens like `agent-alpha-task-1`, **never** `/` or `..` or leading `.`).
> - **Reserved agent names** (`registry`, `global_inbox`, `broadcast`, `tmp`, `new`, `cur`) are rejected.

### Step 1: Register Your Agent Identity & Heartbeat
Before executing tasks, register yourself in the repository:
```bash
dft agent register <agent_id> --type ai
dft heartbeat <agent_id>
```

### Step 2: Spawn Your Own Dimension
Never work directly in `mainline` alongside other agents. Spawn an isolated parallel dimension:
```bash
# Creates an isolated CoW workspace (respecting .gitignore / .dftignore)
dft dimension create <agent_id>-<task_name>
dft dimension enter <agent_id>-<task_name>

# Or spawn from a specific commit/tag (materializes that exact tree & index):
dft dimension create <agent_id>-hotfix --from v0.2.3
```

### Step 3: Inspect Radar Before Modifying Files
Always scan the radar to see if other dimensions are touching the same files:
```bash
# View active modifications across all dimensions
dft radar

# Check for collision hot-zones (files touched in 2+ dimensions)
dft radar --hot
```

### Step 4: Claim Your File Territory
Declare advisory ownership of the files you will modify to prevent collisions:
```bash
# Claim exclusive advisory ownership (with optional TTL)
dft claim src/module_a.rs --ttl 2h

# Or place a hard boundary fence across all dimensions
dft fence src/critical_config.toml

# Audit active claims and fences
dft territory
```
*(Hard fences only block commits that actually add, modify, or delete the fenced path — unmodified inherited files do not block unrelated commits.)*

### Step 5: Implement, Stage, and Commit
Write code normally. Commits in your dimension are isolated and keep both dimension `HEAD` and active `.dft/HEAD` synchronized:
```bash
dft status
dft add src/module_a.rs
dft commit -m "feat(module_a): implement vector optimization"
```

### Step 6: Predictive Conflict Detection (`foresee`, `overlap`, `entropy`)
Before merging back, verify that your timeline has no conflicting hunks:
```bash
# Predict conflicts between your dimension and mainline (in-memory 3-way simulation)
dft foresee <your_dimension> mainline

# Inspect overlapping files/hunks between two dimensions
dft overlap <your_dimension> mainline

# Calculate timeline divergence metric (0.0 = identical, 1.0 = high divergence)
dft entropy <your_dimension> mainline
```

### Step 7: Converge Timelines & Release Territory
When your feature is complete and verified:
```bash
# Return to mainline
dft dimension enter mainline

# Option A: Converge your specific dimension into mainline (ALWAYS pass --into!)
dft converge <your_dimension> --into mainline

# Option B: Multi-branch collapse (true 3-way LCA merge of all active dimensions)
dft collapse

# Release your file claims
dft yield src/module_a.rs

# Clean up your ephemeral dimension (also removes its snapshots)
dft dimension destroy <your_dimension>
```
*(Note: `dft converge`, `dft collapse`, and `dft cascade` return a non-zero exit code when unresolved merge conflicts occur, making them safe for automated CI/agent error handling.)*

---

## 3. Multi-Agent Swarm Communication & Recipes

### Recipe A: Agent-to-Agent Direct Mailbox
AI agents can send structured messages directly through Draft's atomic Maildir queues:
```bash
# Send a message to another agent's mailbox
dft agent send agent-beta "API types updated in shared/types/api.rs"

# Read messages in your own mailbox (broadcast read state is tracked per-agent)
dft agent read agent-alpha
dft agent mark-read agent-alpha <message_id>
```

### Recipe B: Continuous Entanglement (Pair Programming)
When two agents work on tightly coupled files (e.g. Frontend Agent & API Agent):
```bash
# Entangle dimension-api and dimension-frontend on shared API types
dft entangle dimension-api dimension-frontend --paths "shared/types/*"

# Manually trigger a sync pass or inspect logs
dft entangle sync
dft entangle log
```
*(Entanglement uses real last-synced CAS blobs as 3-way merge bases, never propagates `*.conflict.*` sidecars, stops circular bounces, and rejects symlinks escaping the workspace.)*

### Recipe C: Autonomous Background Synchronization (Cronos)
For swarms of 3+ agents working concurrently:
```bash
# Configure watched dimensions and start the detached background daemon
dft cronos config --watch feat-api --target mainline --strategy merge
dft cronos start --interval 30s

# Check status, WAL integrity, and sync history
dft cronos status
dft cronos wal
dft cronos log

# Stop gracefully (SIGTERM with lock-verified PID identity)
dft cronos stop
```
*(Cronos skips already-merged ancestors/synced commits to prevent tick commit bloat, rotates `sync.log` at 10 MiB, compacts WAL records after recovery, and rolls back interrupted transactions on startup.)*

### Recipe D: Non-Destructive Dimension Inspection & Snapshots
Peek into another agent's dimension without switching workspaces:
```bash
# Read a file in another dimension directly (strictly contained inside its worktree)
dft observe dimension-beta src/engine.rs

# Create and restore point-in-time snapshots safely (locked per dimension)
dft snapshot create before-refactor
dft snapshot list
dft snapshot restore before-refactor
```

### Recipe E: Authenticated Remote Sync & Maintenance
Push only reachable objects to a self-hosted DraftMultiverse server (`dft server`) or local bare remote:
```bash
# NEVER embed passwords/tokens inside remote URLs! Use env vars instead:
export DFT_TOKEN="dft_pat_..."

# Add remote and push reachable commits for your branch
dft remote add origin http://127.0.0.1:3333/owner/repo.dft
dft push origin main

# Repository integrity & safe fail-closed garbage collection
dft fsck
dft gc --prune
```

---

## 4. Safety Invariants for AI Agents

1. **NEVER touch fenced paths**: Check `dft territory` before editing; hard fences reject staged/committed modifications (including normalized `../` aliases) owned by another dimension.
2. **Use valid single-segment names**: Dimension names and agent IDs must match `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$` — never use `/`, `..`, leading `.`, or reserved agent names.
3. **Always pass `--into mainline` on `dft converge`**: Writing `dft converge dim mainline` without `--into` treats `mainline` as a source dimension rather than the merge target.
4. **Always check `dft radar --hot` and `dft foresee`**: Coordinate via `dft agent send` if a file is in a hot zone, and verify zero conflicts before converging.
5. **Keep credentials out of URLs and CLI args**: Authenticate against `dft server` via `DFT_TOKEN` / `DRAFT_TOKEN` env vars or `0600` `.dft/dft.toml`, never `https://user:pass@...`.
6. **Keep dimensions ephemeral & repo clean**: Destroy completed dimensions (`dft dimension destroy <name>`), yield claims (`dft yield --all`), and run `dft gc --prune` periodically to reclaim unreachable CAS objects.
7. **Check exit codes & `--json` output**: All Layer-2 commands support `--json` and return non-zero exit codes on merge conflicts, fence violations, or invalid refs.
