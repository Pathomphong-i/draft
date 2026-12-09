<p align="center">
  <img src="docs/assets/draft_icon.jpg" width="160" height="160" alt="Draft VCS Logo" style="border-radius: 32px; box-shadow: 0 0 35px rgba(88,166,255,0.45); border: 2px solid rgba(88,166,255,0.35);" />
</p>

# Draft (`dft`) — The Multiverse Version Control System

> 🚀 **The Multi-Agent Concurrency Engine**:  
> **Deploy multiple autonomous AI agents to code across parallel branches simultaneously — with zero disk bloat, zero lock collisions, and automated convergence. Build and ship faster than ever before.**

[![License: GPL v2](https://img.shields.io/badge/License-GPL%20v2-blue.svg)](LICENSE)
[![Language: Rust](https://img.shields.io/badge/Language-Rust%202021-orange.svg)](https://www.rust-lang.org/)
[![Live Web Demo](https://img.shields.io/badge/Live_Demo-GitHub%20Pages-22c55e.svg)](https://pathomphong-i.github.io/draft/)
[![Sponsor on GitHub](https://img.shields.io/badge/Sponsor_Us-GitHub%20Sponsors-ff69b4.svg)](https://github.com/open-source/sponsors)
[![GitHub Stars](https://img.shields.io/github/stars/Pathomphong-i/draft?style=social)](https://github.com/Pathomphong-i/draft)
[![Status: Active Development](https://img.shields.io/badge/Status-Active%20Development-blue.svg)](#)
[![Performance: CoW Reflink](https://img.shields.io/badge/CoW_Workspace-APFS%20clonefile%20%2F%20FICLONE-cyan.svg)](#)
[![Architecture: Lock-Free CAS](https://img.shields.io/badge/Storage-Verified%20SHA--256%20CAS-purple.svg)](#)
[![Tests: 490 Passing](https://img.shields.io/badge/Tests-490%20Passing%20%7C%200%20Warnings-brightgreen.svg)](#)
[![Web Platform: DraftMultiverse](https://img.shields.io/badge/GUI-DraftMultiverse-violet.svg)](https://pathomphong-i.github.io/draft/)

> *"In classical philosophy, Chronos (Χρόνος) forces all actions into a single linear sequence. In Draft, Kairos (Καιρός) lets parallel minds build concurrently until the opportune moment of convergence."*

---

### 📑 Quick Navigation & Tutorials
- ⚡ **[Why Draft for AI Agents?](#-the-concurrency-evolution-why-draft-for-ai-agents)** — How Draft solves multi-agent concurrency
- 📦 **[Installation Guide](#1-installation)** — Universal script, Homebrew, Cargo, or from source
- 🎯 **[Tutorial 1: 100% Familiar Git Quickstart](#2-quickstart-100-familiar-git-muscle-memory)** — Everyday commands, Git muscle memory & fast shortcuts
- 🌌 **[Tutorial 2: Concurrent Parallel Dimensions](#3-step-by-step-tutorial-concurrency-in-parallel-dimensions)** — Instant CoW workspaces, territory claims, and radar
- 🐙 **[Tutorial 3: Hybrid Workflow (Draft + GitHub)](#4-seamless-hybrid-workflow-develop-in-parallel-with-draft--push-to-git)** — Supercharge your existing Git repos without breaking CI/CD
- 🤖 **[Tutorial 4: AI Agent Orchestration (`SKILL.md`)](#-how-to-use-skillmd-with-your-ai-agents)** — 8-step protocol for Claude Code, Antigravity, Cursor & Swarms
- 🖥️ **[Tutorial 5: Self-Hosted Web Platform (`dft ui`)](#8-self-hosting-draftmultiverse-web--remote-server)** — Launching the real-time Spacetime DAG & radar web GUI
- 📋 **[Comprehensive Command Matrix](#-comprehensive-command-matrix)** — Complete command reference table

---

![DraftMultiverse 3D Architecture](docs/assets/draft_multiverse_3d.jpg)

---

## 🎭 The "Multiverse on GitHub" Paradox

![Built a Multiverse Engine for Parallel AI Swarms... But We Still Need the GitHub Community!](docs/assets/draft_github_meme.jpg)

> *"We built Draft (`dft`) for concurrent AI swarms... but we still can't live without the GitHub community!"* 🐙💖

When Git was introduced in 2005, version control was designed around mailing lists and patch exchanges. But in 2026, **the developer world, open-source contributors, and AI swarms thrive in GitHub's collaborative gravity well**.

- 🌌 **We develop Draft using Draft**: Internally, our parallel dimensions, lock-free content-addressable storage (CAS), and predictive 3-way merges are 100% dogfooded with `dft`.
- 🐙 **We ❤️ the GitHub Community**: We host our open-source project and interactive demo on GitHub because this is where developers star repositories, report issues, submit PRs, and collaborate. We are proud to build together with the open-source community!

### 💖 Community Goal: Funding Sovereign `draftmultiverse.org`

> [!TIP]
> ### 🪐 Sovereign Multiverse Infrastructure Goal
> Today, Draft's code, releases, and interactive web playground are powered directly by **GitHub** and **GitHub Pages**.
>
> If the community finds Draft valuable and we receive enough community support through donations and sponsorships, **we will fund, build, and deploy a dedicated, 24/7 sovereign server cluster on `draftmultiverse.org`** — featuring decentralized remote repo synchronization, headless multiverse servers, and distributed AI agent fleet coordinators!
>
> 👉 **[Support the Project on GitHub Sponsors](https://github.com/open-source/sponsors)** | [Sponsor @Pathomphong-i](https://github.com/sponsors/Pathomphong-i)

---

## ⚡ The Concurrency Evolution: Why Draft for AI Agents?

**Git was engineered in 2005 for human developers working on a single checked-out working tree.**  
**Draft (`dft`) was architected in 2026 as a concurrency engine for autonomous AI swarms and human teams.**

> [!TIP]
> ### ⚡ Build Faster with Autonomous Swarms
> Instead of waiting for one agent or developer to finish before switching branches, **Draft lets you dispatch multiple AI agents to write code across parallel dimensions at the exact same time**. They code concurrently, sense each other in real-time via cross-dimension radar, and converge cleanly into mainline without lock collisions — making you build and ship software drastically faster.

### Why AI Agent Swarms Need Specialized Version Control

Git is the gold standard for human software collaboration, but autonomous AI agents introduce a fundamentally new operational paradigm:

1. **Parallel Execution (vs. Serial Staging)**: Humans naturally focus on one task at a time, switching branches sequentially. Autonomous AI agents, however, work best when deployed concurrently in swarms (e.g., frontend, backend, test generation, and migrations simultaneously). Traditional single-checkout models require multiple full directory clones or manual worktree configurations that duplicate disk storage and build artifacts. Draft creates isolated Copy-on-Write (CoW) parallel workspaces in **~94–120 ms for 1,000 files** (up to **2.1x faster than Git** and **3.7x faster than `jj`**) with APFS/Btrfs physical extent sharing and automatic `DaftIgnore` pruning of `target/`, `node_modules/`, and `venv/`.
2. **Machine-Readable Coordination (vs. Silent Edits)**: Humans coordinate through chat, standups, and code reviews. AI agents lack ambient awareness of peer agents working in the repository. Draft's **Cross-Dimensional Radar** (`dft radar`) and **Territory Claims** (`dft claim` / `dft fence`) provide real-time programmatic awareness of active file modifications across branches, preventing collisions before they happen.
3. **Predictive Foresight (vs. Reactive Conflict Halts)**: Interactive conflict markers work well for human developers who can resolve them in an editor. For autonomous agent loops, discovering conflicts mid-merge halts unattended pipelines. Draft's **Predictive Merge Foresight** (`dft foresee`) simulates 3-way reconciliation in memory beforehand, enabling agents to verify clean integration before committing to a merge.
4. **Lock-Free Swarm Concurrency**: When multiple agents commit simultaneously, shared repository index locks can serialize operations. Draft provides independent staging indexes and ref pointers for each dimension, allowing dozens of AI workers to commit in parallel with zero lock contention.

### What Draft (`dft`) Delivers:
- 🌌 **Parallel Dimensions**: Spawn isolated, Copy-on-Write (CoW) workspaces via kernel reflinks (`clonefile` / `FICLONE`) sharing a lock-free, SHA-256 verified Content-Addressable Storage (CAS) engine with automatic `DaftIgnore` pruning.
- 📡 **Cross-Dimensional Radar**: Real-time sensing of file access and write operations across all concurrent dimensions.
- 🔮 **Predictive Merge Foresight (`dft foresee`)**: In-memory simulation of 3-way merges *before* branch integration occurs.
- 🔒 **Territory Leasing & Boundary Fences**: Advisory path leases (`dft claim`) and hard exclusionary barriers (`dft fence`) to prevent accidental agent collisions.
- 🔗 **Continuous Entanglement (`dft entangle`)**: Bi-directional live auto-synchronization of specific files across parallel dimensions.
- ⏰ **Autonomous Sync Daemon (`dft cronos`)**: Background continuous 3-way tree convergence engine.
- 🌊 **Multi-Branch Collapse (`dft collapse`)**: Reconcile and merge all active parallel dimensions back into mainline in one atomic command.
- 🖥️ **Self-Hosted Developer Web Platform**: Web interface (`dft ui`) featuring live file tree browsing, syntax-highlighted blob viewing, Myers diff inspections, interactive Spacetime DAG visualization, and an embedded terminal console.
- 🪐 **Decentralized Remote Sync (`DraftMultiverse`)**: Native remote push/pull protocol without dependence on third-party git hosts.

---

## 📖 Backstory & Philosophy: From Chronos to Kairos

### The Multi-Agent Orchestration Challenge
In 2026, autonomous AI engineering agents transitioned from novelty to necessity. Engineering teams attempted to orchestrate teams of specialized AI agents working concurrently on single repositories:
- **Agent Alpha**: Database engine & migration rewrite.
- **Agent Beta**: HTTP REST & WebSocket API layer.
- **Agent Gamma**: Web frontend UI components.
- **Agent Delta**: Comprehensive integration test suites.
- **Agent Epsilon**: Memory profiling and algorithmic optimizations.

When multiple autonomous agents execute simultaneously, traditional single-worktree workflows face a new operational reality:
- Sequential branch checkouts in a shared directory can overwrite uncommitted files generated by parallel agents.
- Managing multiple full repository clones multiplies disk usage and duplicates gigabytes of dependencies and build artifacts.
- Reactive merge conflict resolution halts automated pipelines, requiring manual human intervention.

In ancient thought, the Greeks distinguished two forms of time: **Chronos (Χρόνος)**, the quantitative, sequential progression of linear events, and **Kairos (Καιρός)**, the qualitative, opportune moment of harmony and action. Traditional version control was organized around *Chronos*—a single linear progression tailored for one developer focusing on one branch at a time. **Draft was built to bring Kairos (Καιρός) and Metis (Μῆτις, foresight) to multi-agent development**, enabling parallel dimensions to evolve independently and converge into **Harmonia (Ἁρμονία)** without collision.

### Why Draft: Purpose-Built for Autonomous AI Swarms

Content-addressable storage (CAS), cryptographically verified acyclic commit graphs, and immutable blob snapshots are proven foundations of version control. Draft embraces these core CAS principles while introducing a next-generation concurrency architecture engineered specifically for AI swarms:

1. **Agile Working Drafts**: We named this system **Draft (`draft` / `dft`)** because every parallel dimension represents an agile, working *draft* of your project. Instead of forcing developers and agents to commit every early experiment into a single rigid working-tree sequence, Draft allows agents and developers to iterate on preliminary drafts concurrently before bringing them together into mainline.
2. **Instant Copy-on-Write Dimensions**: Traditional clone-and-checkout setups copy every file and build directory. Draft creates isolated filesystem namespaces in milliseconds via kernel reflinks (`clonefile` on APFS, `ioctl(FICLONE)` on Linux Btrfs/XFS/ZFS) while pruning build caches (`target/`, `node_modules/`, `venv/`), sharing physical disk extents until modified.
3. **Machine-Readable Inter-Agent Coordination**: Autonomous agents lack ambient human coordination. Draft equips agents with real-time cross-dimension radar (`dft radar`), advisory path claims (`dft claim`), and boundary fences (`dft fence`) so they stay aware of peer agents.
4. **Predictive In-Memory Merge Foresight (`dft foresee`)**: While human developers can resolve interactive conflicts, headless AI loops require predictive simulation to verify conflict-free integration before initiating convergence.
5. **Seamless Synergy with Git**: Draft is designed to complement Git, not replace it. Teams can accelerate local multi-agent concurrency with Draft dimensions, and then push clean, standard commits upstream to GitHub or GitLab for code review and CI/CD pipelines.

---

## 🤖 How to Use `SKILL.md` with Your AI Agents

Draft ships with an open-standard agent skill manifest located at [**`SKILL.md`**](SKILL.md) in the root of the repository. It teaches AI coding agents (such as Google Antigravity, Claude Code, Cursor, Windsurf, GitHub Copilot, and autonomous agent swarms) how to work in parallel dimensions without stepping on each other's code.

```
                     ┌──────────────────────────────────────────────┐
                     │          Autonomous AI Coding Agent          │
                     │  (Antigravity / Claude / Cursor / Swarms)    │
                     └──────────────────────┬───────────────────────┘
                                            │ Reads SKILL.md
                                            ▼
                     ┌──────────────────────────────────────────────┐
                     │          8-Step Draft Agent Protocol         │
                     │  • Register & private CoW dimension          │
                     │  • Check radar & lease file claims           │
                     │  • Lock-free private commit & in-memory merge│
                     │  • Foresee 3-way conflicts & safe converge   │
                     └──────────────────────────────────────────────┘
```

### 1. Equip Your Agent with `SKILL.md`

Depending on your development environment or AI tool, here is how to activate `SKILL.md`:

#### 🌌 Google Antigravity & Agentic IDEs
Draft's [`SKILL.md`](SKILL.md) contains native YAML frontmatter compliant with agent skill protocols:
- Simply open the repository in Antigravity or an Agentic IDE.
- The assistant automatically indexes [`SKILL.md`](SKILL.md) and switches to multiverse-aware workflows when creating feature dimensions or executing tasks.

#### ⚡ Claude Code & Terminal LLM Assistants
Pass `SKILL.md` directly into your terminal agent prompt or system context:
```bash
# Example invocation with Claude Code:
claude "Read SKILL.md and implement the JWT authentication module following the 8-step Draft agent protocol."
```

#### 💻 Cursor, Windsurf, & GitHub Copilot
In your agent chat panel, reference the skill file using the `@` symbol:
> *"@SKILL.md Follow the Draft agent protocol: spawn an isolated dimension, claim `src/auth.rs`, implement the feature, run `dft foresee`, and converge back into mainline."*

#### 🐝 Multi-Agent Swarms (LangGraph, CrewAI, AutoGen, Custom Scripts)
When initializing autonomous swarms programmatically in Python, TypeScript, or Rust, inject `SKILL.md` into the agent's system instructions:
```python
# Load the Draft skill into your agent fleet
with open("SKILL.md") as f:
    draft_skill_manifest = f.read()

agent_worker = Agent(
    role="Backend Engine Developer",
    system_prompt=f"You operate inside a Draft VCS repository. Strictly adhere to this operational protocol:\n{draft_skill_manifest}"
)
```

---

### 2. The 8-Step Concurrency Protocol Every Agent Follows

When agents read [`SKILL.md`](SKILL.md), they automatically follow an isolated, conflict-free workflow:

```
┌─────────────────────────────────────────────────────────────────┐
│ 1. Register:    dft agent register <id> --type ai               │
│ 2. Dimension:   dft dimension create <id>-<task_name>           │
│ 3. Radar:       dft radar --hot                                 │
│ 4. Claim:       dft claim <file_path>                           │
│ 5. Code & Save: dft add . && dft commit -m "feat: ..."          │
│ 6. Foresee:     dft foresee <dimension> mainline                │
│ 7. Converge:    dft converge <dimension> --into mainline        │
│ 8. Yield:       dft yield <file_path>                           │
└─────────────────────────────────────────────────────────────────┘
```

1. **Register Identity**: The agent registers its worker ID to participate in the local fleet:
   ```bash
   dft agent register agent-coder --type ai
   dft heartbeat agent-coder
   ```
2. **Create Private Dimension**: Spawns an isolated Copy-on-Write workspace using a safe single-segment name (no `/` or `..`):
   ```bash
   dft dimension create agent-coder-auth-feature
   dft dimension enter agent-coder-auth-feature
   ```
3. **Scan Radar**: Scans for active hot zones to verify if another agent is modifying nearby modules:
   ```bash
   dft radar --hot
   ```
4. **Lease Territory (`dft claim`)**: Claims advisory leases on the files it will edit to prevent other agents from colliding:
   ```bash
   dft claim src/auth.rs
   ```
5. **Code & Commit Locally**: Makes edits and commits with zero lock contention against other agents:
   ```bash
   dft add src/auth.rs
   dft commit -m "feat(auth): implement token verification"
   ```
6. **Predict Conflicts In-Memory (`dft foresee`)**: Simulates 3-way reconciliation in RAM in **~39–66 ms** (500–1,000 files) to verify clean convergence before touching mainline:
   ```bash
   dft foresee agent-coder-auth-feature mainline
   ```
7. **Converge into Mainline**: Reconciles the feature cleanly (always pass `--into`):
   ```bash
   dft dimension enter mainline
   dft converge agent-coder-auth-feature --into mainline
   ```
8. **Yield Claims & Teardown**: Releases file claims and destroys the ephemeral dimension:
   ```bash
   dft yield src/auth.rs
   dft dimension destroy agent-coder-auth-feature
   ```

*(For peer-to-peer agent mailboxes, background daemon automation, and CI/CD pipelines, see [Section 6: Orchestrating AI Agents with SKILL.md](#6-orchestrating-ai-agents-with-skillmd) below).*

---

## 🔬 Deep Technical Architecture

```
                               ┌───────────────────────────┐
                               │   DraftMultiverse (GUI)    │ (Web Platform on :3333)
                               └─────────────┬─────────────┘
                                             │
                               ┌─────────────▼─────────────┐
                               │   daft-cli (`dft` binary) │
                               └─────────────┬─────────────┘
                ┌────────────────┬───────────┴───────────┬────────────────┐
                │                │                       │                │
                ▼                ▼                       ▼                ▼
       ┌─────────────────┐ ┌───────────┐         ┌──────────────┐ ┌───────────────┐
       │ daft-convergence│ │ daft-sync │         │  daft-agent  │ │ daft-awareness│
       └────────┬────────┘ └─────┬─────┘         └──────┬───────┘ └───────┬───────┘
                │                │                      │                 │
                └───────────┬────┴──────────────────────┘                 │
                            ▼                                             │
                  ┌──────────────────┐                                    │
                  │  daft-dimension  │◄───────────────────────────────────┘
                  └─────────┬────────┘
                            ▼
                  ┌──────────────────┐
                  │    daft-core     │ (CAS, Index, Myers Diff, Refs, Engine)
                  └──────────────────┘
```

### 1. Content-Addressable Storage (CAS) Engine
- **Hashing**: Cryptographic SHA-256 producing 32-byte direct digest identifiers (`ObjectId = [u8; 32]`, formatted as 64-character hex strings).
- **Object Framing**: Canonical git-compatible envelope framing:
  $$\text{Payload} = \langle\text{type}\rangle + \texttt{" "} + \langle\text{length}\rangle + \texttt{"\\0"} + \langle\text{data}\rangle$$
- **Compression**: Deflate/zlib streaming compression (level 6) stored in loose fanout directories: `.dft/objects/xx/yyyy...`.
- **Safe Streaming I/O & Integrity**: Zero-`unsafe` buffered streaming zlib decompression with a 256 MiB object cap (preventing zip bombs), single-pass streaming SHA-256 verification on every read, `0o444` read-only atomic `persist_noclobber` writes with `fsync`, and fast header-only metadata reads (`read_header`).
- **Primitive Objects**:
  - `Blob`: Raw byte payloads with null-byte detection for binary differentiation.
  - `Tree`: Lexicographically sorted vectors of file mode, object name, and target SHA-256 ID.
  - `Commit`: Immutable snapshot pointer containing tree hash, parent hashes, committer/author signature tuples (name, email, epoch timestamp), and commit message.
  - `Tag`: Cryptographic pointer linking an arbitrary object to an annotated signature.

### 2. Copy-on-Write (CoW) Workspace Engine
- **Sub-Second Forking**: When a parallel dimension is spawned, Draft leverages kernel-level reflink primitives with automatic `DaftIgnore` pruning:
  - **macOS**: `clonefile()` (`CLONE_NOFOLLOW | CLONE_NOOWNERCOPY`) via Apple File System (APFS).
  - **Linux**: `ioctl(FICLONE)` with permission preservation on Btrfs, XFS, and ZFS.
  - **Safe Fallback**: Multi-threaded Rayon byte copy fallback on filesystems without reflink support (never unsafe mutable hardlinks, guaranteeing strict cross-dimension write isolation).
- **Storage Metrics**: Spawning an isolated 1,000-file dimension workspace completes in **~94–120 ms** (up to **2.1x faster than Git** and **3.7x faster than `jj`**) while sharing underlying APFS/Btrfs physical file extents until modified (0 KB additional physical file data blocks on CoW filesystems) and excluding build caches (`target/`, `node_modules/`, `venv/`).
- **Concurrency Isolation**: Each dimension maintains its own independent working directory, index (`.dft/dimensions/<name>/index`), and branch ref pointer, sharing the root CAS object pool without lock contention.

### 3. Differential Analysis & 3-Way Tree Reconciliation
- **Myers Algorithm**: Linear-space divide-and-conquer implementation of Eugene Myers' difference algorithm (`O(N + M)` memory with bounded edit-distance fallback so 50k+ line files never trigger OOM), preserving CRLF/trailing newlines and treating non-UTF-8 payloads safely as binary.
- **Tree Merge Engine (`merge_trees_3way`)**:
  - Graph traversal locates the Lowest Common Ancestor (LCA) commit.
  - Generates 3-way disjoint hunk sets: *Base* ($O$), *Ours* ($A$), and *Theirs* ($B$).
  - Clean non-overlapping hunks are auto-resolved into the target index.
  - Overlapping edits automatically emit diff3 standard conflict markers:
    ```
    <<<<<<< ours (dimension-a)
    modified code from dimension A
    ||||||| base
    original base code
    =======
    concurrent code from dimension B
    >>>>>>> theirs (dimension-b)
    ```

### 4. Timeline Divergence Metric ($H$)
Draft computes a quantitative divergence score $H(D_A, D_B) \in [0.0, 1.0]$ between any two dimensions across four weighted components:
$$H(D_A, D_B) = 0.50 \cdot C_{\text{commits}} + 0.25 \cdot F_{\text{files}} + 0.15 \cdot T_{\text{trees}} + 0.10 \cdot L_{\text{lines}}$$

- **$C_{\text{commits}}$**: Distance in the commit DAG from their Lowest Common Ancestor (LCA).
- **$F_{\text{files}}$**: Ratio of concurrently modified files over total tracked files.
- **$T_{\text{trees}}$**: Jaccard distance between the dimension tree snapshots: $1 - \frac{|T_A \cap T_B|}{|T_A \cup T_B|}$.
- **$L_{\text{lines}}$**: Overlapping hunk modifications in shared files.

#### Divergence Risk Tiers:
- $H = 0.0$: Identical state (clean fast-forward possible).
- $0.0 < H \le 0.15$: Negligible divergence (clean auto-merge expected; minimal file overlap).
- $0.15 < H \le 0.35$: Low divergence (auto-merge expected).
- $0.35 < H \le 0.65$: Moderate divergence (cross-file edits require awareness).
- $H > 0.65$: High divergence (elevated collision risk; pre-conflict warnings triggered).

---

## 🚀 Complete Tutorial & Hands-On Guide: How to Use Draft (`dft`)

### 1. Installation

#### A. Standalone Universal Installer (macOS & Linux)
Zero-dependency instant installer for workstations and CI/CD runners:
```bash
curl -fsSL https://raw.githubusercontent.com/Pathomphong-i/draft/main/install.sh | sh
```

#### B. Cargo (Rust)
```bash
cargo install --git https://github.com/Pathomphong-i/draft.git daft-cli
```

#### C. Homebrew (macOS & Linux)
```bash
brew install Pathomphong-i/draft/dft
```

#### D. Building from Source
```bash
# Clone the repository
git clone https://github.com/Pathomphong-i/draft.git
cd draft

# Build optimized release binaries
cargo build --release

# Install globally into your cargo bin path
cargo install --path crates/daft-cli

# Verify dft command
dft --version
```

---

### 2. Quickstart: 100% Familiar Git Muscle Memory

If you know Git, you already know Draft (`dft`). There is **zero learning curve** for your everyday development workflow. All core commands and flags work identically:

```bash
# Initialize a new repository
dft init my-project
cd my-project

# Configure your identity (global or local)
dft config --set user.name "Your Name"
dft config --set user.email "you@example.org"

# Stage and commit files — exactly like Git
echo "fn main() { println!(\"Hello World\"); }" > main.rs
dft add main.rs
dft commit -m "feat: initial commit"

# Check status, commit logs, and diffs
dft status
dft log
dft diff
```

#### ⚡ Everyday Command Cheat Sheet & Modern CLI Shortcuts

Just like modern developer tools (`gh`, `cargo`, `docker`, `rg`), Draft includes **built-in ergonomics and fast aliases**:

| Everyday Task | Git Command | Draft Command (`dft`) | Fast Modern Alias |
|:---|:---|:---|:---|
| **Repository Init** | `git init` | `dft init` | |
| **Check Status** | `git status` | `dft status` | `dft st` |
| **Stage Changes** | `git add .` | `dft add .` | |
| **Commit Changes** | `git commit -m "..."` | `dft commit -m "..."` | `dft ci -m "..."` |
| **Inspect Differences** | `git diff` | `dft diff` | `dft di` |
| **View Commit History** | `git log` | `dft log` | `dft l` |
| **Create & Switch Branch** | `git checkout -b feat` | `dft checkout -b feat` | `dft co -b feat` / `dft sw feat` |
| **List Branches** | `git branch` | `dft branch` | `dft br` |
| **Merge Branch** | `git merge feat` | `dft merge feat` | |
| **Shelve Changes** | `git stash` | `dft stash` | |

#### 🚀 Multiverse Commands & Fast Shortcuts

When you are ready to unleash parallel AI swarms or concurrent feature branches:

| Multiverse Workflow | Full Command | Fast CLI Shortcut |
|:---|:---|:---|
| **List Parallel Dimensions** | `dft dimension list` | `dft dim ls` |
| **Create New Dimension** | `dft dimension create <name>` | `dft dim new <name>` *(or `dft dim add`)* |
| **Switch Active Dimension** | `dft dimension enter <name>` | `dft dim switch <name>` *(or `dft dim cd`)* |
| **Destroy Dimension** | `dft dimension destroy <name>` | `dft dim rm <name>` *(or `dft dim delete`)* |
| **Scan Collision Radar** | `dft radar` | `dft scan` |
| **Predict Merge Conflicts** | `dft foresee <dim1> <dim2>` | `dft predict <dim1> <dim2>` |

> 💡 **Modern CLI Standards**:
> - **Universal Help**: Add `--help` to any command (e.g., `dft --help`, `dft commit --help`, `dft dim --help`) for clear, colored usage guides.
> - **Machine-Readable JSON**: Add `--json` to any command (`dft status --json`, `dft dim ls --json`) for automated scripting and agent integrations.
> - **Quiet & Verbose Modes**: Use `-q` / `--quiet` for silent operation or `-v` / `--verbose` for detailed execution traces.

---

### 3. Step-by-Step Tutorial: Concurrency in Parallel Dimensions

Draft's defining feature is **instant, isolated Copy-on-Write workspaces ("dimensions")**. While standard Git limits you to a single checked-out working tree, Draft lets multiple developers or autonomous AI agents build across separate branches at the exact same time without lock collisions or duplicate disk bloat.

#### What is a Dimension?
A dimension is an isolated workspace created in **0.06 seconds** via kernel-level Copy-on-Write reflinks (`clonefile` on macOS APFS, `ioctl(FICLONE)` on Linux Btrfs/XFS/ZFS). Clean files consume **0 KB** of additional physical disk because they share underlying CAS storage blocks. Modifications allocate new blocks strictly on write.

```
Root Mainline Repository
   │
   ├── Dimension: feat-auth  (.dft/dimensions/feat-auth/workspace)  [Agent / Dev 1]
   └── Dimension: feat-api   (.dft/dimensions/feat-api/workspace)   [Agent / Dev 2]
```

#### Step 1: Create Parallel Dimensions
Spawn dedicated dimensions for each feature or AI agent in milliseconds:
```bash
# Create two isolated dimensions
dft dim new feat-auth
dft dim new feat-api

# List all active dimensions and their status
dft dim ls
# Output:
#   feat-auth  [clean]
#   feat-api   [clean]
# * mainline   [clean]
```

#### Step 2: Work Inside an Isolated Dimension
You can work inside a dimension in two ways:
- **Option A (CLI Context Switch)**: Change the active branch context in your current terminal:
  ```bash
  dft dim switch feat-auth
  # Now all dft commands (add, commit, status) apply to feat-auth
  ```
- **Option B (Direct Workspace Folder)**: Point an AI agent, background script, or IDE directly to the dimension's isolated folder:
  ```bash
  cd .dft/dimensions/feat-auth/workspace
  # Work directly on files here without affecting mainline or other dimensions
  ```

#### Step 3: Prevent Collisions with Advisory Territory Claims (`dft claim`)
When multiple agents or engineers code concurrently, prevent accidental collisions on shared files:
```bash
# Claim an advisory lease on authentication files (TTL: 1 hour)
dft claim src/auth.rs --ttl 3600
```
If another agent attempts to edit or claim `src/auth.rs`, Draft immediately alerts them of the active lease. When finished, release the lease:
```bash
dft yield src/auth.rs
```

#### Step 4: Sense Fleet Activity with Real-Time Radar (`dft scan`)
Check which files are actively being touched across all other dimensions:
```bash
# Scan active file modifications across the multiverse
dft scan --hot
```
Draft outputs real-time activity metrics and highlights concurrent "hot zones" before merge time.

#### Step 5: Simulate Merges in Memory with Predictive Foresight (`dft predict`)
Before merging, simulate the 3-way tree reconciliation purely in memory without modifying your disk:
```bash
# Predict merge outcome between feat-auth and mainline
dft predict feat-auth mainline
# Output:
#   [FORESEE] Simulated 3-way merge between 'feat-auth' and 'mainline'
#   [FORESEE] Clean auto-merge predicted: 0 conflicts detected.
#   [FORESEE] Divergence Metric: H = 0.04 (minimal divergence)
```
If conflicts are detected, the simulation reports the exact conflicting files and lines so the agent can adjust *before* attempting the merge.

#### Step 6: Converge & Collapse into Mainline
When features are tested and ready:
```bash
# Return to mainline
dft dim switch mainline

# Converge a specific dimension into mainline
dft converge feat-auth --into mainline

# OR collapse all active dimensions back into mainline atomically in one command:
dft collapse
```

#### Step 7: Clean Up Completed Dimensions
Once changes are converged into mainline, safely tear down the temporary dimensions:
```bash
dft dim rm feat-auth
dft dim rm feat-api
```

---

### 4. Seamless Hybrid Workflow: Develop in Parallel with Draft → Push to Git

You do not need to replace your organization's Git infrastructure, GitHub Pull Request workflows, or existing CI/CD pipelines to harness the concurrency power of Draft. You can use **Draft as a local concurrency acceleration layer** on top of any existing Git repository:

> **"Develop in the Multiverse with Draft, Ship to the World with Git."**

```
                     ┌────────────────────────────────────────────────────────┐
                     │              Existing Git Repository (.git)            │
                     │          (GitHub / GitLab / Bitbucket / Upstream)      │
                     └───────────────────────────▲────────────────────────────┘
                                                 │
                                 git push origin main / dft export
                                                 │
                               ┌─────────────────┴──────────────────┐
                               │       Draft Mainline Working Tree   │
                               │        (Converged, Tested, Clean)  │
                               └─────────────────▲──────────────────┘
                                                 │
                                   dft collapse / dft converge
                                                 │
                   ┌─────────────────────────────┼─────────────────────────────┐
                   │                             │                             │
        ┌──────────▼───────────┐      ┌──────────▼───────────┐      ┌──────────▼───────────┐
        │  Dimension: dim-auth │      │  Dimension: dim-api  │      │  Dimension: dim-ui   │
        │  (Agent / Dev 1)     │      │  (Agent / Dev 2)     │      │  (Agent / Dev 3)     │
        │  • CoW Workspace     │      │  • CoW Workspace     │      │  • CoW Workspace     │
        │  • Exclusive Claim   │      │  • Exclusive Claim   │      │  • Exclusive Claim   │
        │  • Hot-Zone Radar    │      │  • Hot-Zone Radar    │      │  • Hot-Zone Radar    │
        └──────────────────────┘      └──────────────────────┘      └──────────────────────┘
                   ▲                             ▲                             ▲
                   └─────────────────────────────┼─────────────────────────────┘
                                                 │
                                Shared Content-Addressable Storage (CAS)
                                      Zero Duplicate Disk Blocks
```

#### Why Combine Draft with Git?

| Concurrency Dimension | Traditional Git / Worktrees | Draft Multiverse Swarm |
|:---|:---|:---|
| **Workspace Creation Speed (1,000 files)** | 172 ms – 1,476 ms (1–10 `git worktree`s) | **120 ms – 944 ms** (APFS/Btrfs CoW + `DaftIgnore` pruning) |
| **Disk Footprint** | Multiplies linearly per full clone or separate working tree (GBs) | **0 KB** additional blocks until modified (CoW) |
| **Branch Switching Overhead** | Must stash, commit, or clean working tree | Zero overhead: each dimension is an isolated workspace |
| **Multi-Agent Awareness** | Isolated (agents lack inter-branch visibility) | **Real-Time Radar (`dft radar`)** & Territory Claims |
| **Merge Conflict Triage** | Reactive (conflicts discovered during merge) | **Predictive: `dft foresee`** flags collisions in advance |
| **Upstream Compatibility** | Native | **Fully Compatible**: push standard Git commits to GitHub/GitLab |

---

#### Step-by-Step Guide: The Parallel Draft → Git Push Flow

##### Step 1: Enable Draft in Your Existing Git Repository
Navigate to your current project. Draft lives harmoniously alongside `.git/` without altering your Git status:
```bash
cd my-existing-git-repo

# Initialize Draft VCS engine (.dft/)
dft init

# Keep Draft internal state untracked in Git
echo ".dft/" >> .gitignore
git add .gitignore && git commit -m "chore: enable Draft parallel multiverse engine"
```

##### Step 2: Spawn Parallel Dimensions for Features or AI Agents
Instead of fighting branch switches or juggling multiple working tree clones, spawn parallel dimensions in milliseconds:
```bash
# Instant CoW branches for concurrent tasks (using fast shortcuts or full commands)
dft dim new feat-auth        # or: dft dimension create feat-auth
dft dim new feat-billing     # or: dft dimension create feat-billing
dft dim new feat-docs        # or: dft dimension create feat-docs

# Verify your multiverse fleet
dft dim ls                   # or: dft dimension list
#   feat-auth     [clean]
#   feat-billing  [clean]
#   feat-docs     [clean]
# * mainline      [clean]
```

##### Step 3: Work Concurrently in Parallel Dimensions
Each dimension operates in complete filesystem isolation under `.dft/dimensions/<name>/workspace`:
- **Developer / Agent Alpha** works on Authentication:
  ```bash
  cd .dft/dimensions/feat-auth/workspace
  dft claim src/auth.rs                    # Claim advisory territory
  # Edit, test, and commit locally within dimension
  dft add src/auth.rs
  dft ci -m "feat(auth): implement JWT token verification"
  ```
- **Developer / Agent Beta** works on Billing concurrently:
  ```bash
  cd .dft/dimensions/feat-billing/workspace
  dft claim src/billing.rs                 # Claim advisory territory
  # Edit, test, and commit locally within dimension
  dft add src/billing.rs
  dft ci -m "feat(billing): add Stripe webhook handler"
  ```

##### Step 4: Proactive Collision Check with Predictive Merge Foresight
Before bringing changes together, verify that no conflicting hunks exist:
```bash
# In-memory simulation of 3-way reconciliation without touching working code
dft predict feat-auth mainline           # or: dft foresee feat-auth mainline
# Output:
#   [FORESEE] Simulated 3-way merge between 'feat-auth' and 'mainline'
#   [FORESEE] Clean auto-merge predicted: 0 conflicts detected.
#   [FORESEE] Divergence Metric: H = 0.04 (minimal divergence)
```

##### Step 5: Converge & Collapse into Mainline
When parallel work is finished and verified, collapse all dimensions or converge specific features back into `mainline`:
```bash
# Return to the root workspace (mainline)
dft dim switch mainline                  # or: dft dimension enter mainline

# Converge features into mainline
dft converge feat-auth --into mainline
dft converge feat-billing --into mainline
dft converge feat-docs --into mainline

# Or collapse all active dimensions into mainline in a single command:
dft collapse
```

##### Step 6: Seamlessly Push to Git / GitHub / GitLab
Your root working tree now contains all converged, tested, and conflict-free changes. Git sees standard working tree modifications ready for upstream:
```bash
# Inspect status using standard Git
git status

# Stage the converged changes
git add src/auth.rs src/billing.rs docs/

# Record as standard Git commits
git commit -m "feat: integrate auth, billing, and docs from parallel swarm"

# Push straight to GitHub, GitLab, or your corporate Git remote!
git push origin main
```

##### Optional: Direct Git Bridge & Import/Export
You can also import existing Git history or export Draft dimensions:
```bash
# Import an existing Git repository into Draft
dft import git

# Export a specific dimension to standard Git format
dft export git --dimension mainline

# Verify compatibility bridge status
dft compat git-bridge
```

> **Tip**: Because Draft converges changes directly into standard working tree files on mainline, you can push integrated commits upstream to GitHub or GitLab without altering your team's existing review processes or CI/CD pipelines.

---

### 5. Architectural Comparison & Empirical Benchmarks: Draft (`dft`) vs. Jujutsu (`jj`) vs. Git

Developers frequently ask how **Draft (`dft`)** compares to **[Jujutsu (`jj`)](https://github.com/jj-vcs/jj)** and **Git**. While all three systems share core foundations in content-addressable storage (CAS) graphs and cryptographic hashing, they were engineered for fundamentally different target personas and concurrency models:

- **Git** was built for **human developers** working in a single checked-out working directory with manual index staging.
- **Jujutsu (`jj`)** was built for **human developers** who want world-class ergonomics: automatic commits (`@`), first-class conflicts recorded inside commits, complete undoability via operation logs (`jj undo`), and branchless stacked diffs.
- **Draft (`dft`)** was built for **autonomous AI agent swarms and parallel dimensions**: fast Copy-on-Write workspaces via kernel reflinks, zero lock collisions under swarm concurrency, real-time cross-branch collision radar, territory leases, predictive in-memory conflict simulation before merge, and hardened OS/memory/disk safety.

---

#### 🏛️ Philosophy & Purpose Divergence

| Architectural Dimension | Git (2005) | Jujutsu (`jj`, 2019+) | Draft (`dft`, 2026) |
|:---|:---|:---|:---|
| **Core Persona** | Human software engineers | Individual human developers | **Concurrent AI Agent Swarms** & human collaborators |
| **Primary Workflow** | Linear branches, manual staging area (`git add`) | Stacked diffs, working copy is a commit (`@`), first-class conflicts | **Parallel Multiverse Dimensions** with zero-disk CoW workspaces |
| **Staging Model** | Explicit index (`.git/index`) | Implicit snapshotting on every command (no staging area needed) | **Per-Dimension Lock-Free Index** (`.dft/dimensions/<name>/index`) |
| **Working Copy Concurrency** | Single checked-out `HEAD`; extra copies require `git worktree add` | Single working copy; extra copies require `jj workspace add` | **Instant CoW Parallel Workspaces** (`dft dimension create`) |
| **Locking & Contention** | Serial `.git/index.lock` contention under parallel access | Operation log serialization; lock contention under simultaneous writes | **Lock-Free Concurrency**: Each dimension has independent index & ref locks |
| **Conflict Resolution Philosophy** | **Interactive**: Halts mid-merge/rebase for manual human resolution | **Recorded in History**: Conflicts stored inside commit tree objects; resolved later | **Predictive & Autonomous**: In-memory 3-way simulation (`dft foresee`) before merge + autonomous background convergence (`dft cronos`) |
| **Cross-Worker Telemetry** | None (designed for independent human checkouts) | None (workspaces operate in isolation) | **Real-Time Cross-Dimension Radar (`dft radar`)** with divergence metric $H$ |
| **Collision Prevention** | None (last write wins or merge conflicts) | None | **Territory Claims (`dft claim`)** & hard barriers (`dft fence`) |
| **History Rewriting & Undo** | Destructive; recovered via append-only reflog | Non-destructive; first-class operation log (`jj op log`, `jj undo`) | Non-destructive; Spacetime DAG, point-in-time snapshots (`dft snapshot`), and vector clocks |
| **Upstream Interoperability** | Native standard | Git-compatible backend (`.jj/repo/store/git`) | **Zero-Intrusion Hybrid Layer**: Run `dft` locally for swarm concurrency, push standard Git commits to GitHub/GitLab |

---

#### 📊 Empirical Performance Benchmarks: Git vs. Jujutsu (`jj`) vs. Draft (`dft`)

All benchmarks below were **retested after full security, durability (`fsync` + SHA-256 read verification), and memory/OS hardening** on Apple Silicon running macOS Darwin arm64 with APFS (Apple File System). Measurements used monotonic nanosecond timers (`time.perf_counter()`), filesystem block reporting (`du -sk`), Darwin kernel process resource telemetry (`/usr/bin/time -l`), and multi-agent concurrency workloads across repositories with **1,000 tracked files** spanning nested directory hierarchies (plus the 10-agent full-stack OmniStack benchmark in [`docs/BENCHMARK_RESULTS.md`](docs/BENCHMARK_RESULTS.md)).

Tool versions tested: **Git 2.54.0 (Apple Git-157)**, **Jujutsu (`jj`) 0.45.1**, and **Draft (`dft`) 0.2.3 (hardened release build)**.

---

##### 1. Parallel Workspace Creation & Scaling (1, 5, and 10 Workspaces on 1,000 Tracked Files)
Measuring wall-clock time to spawn isolated, independent workspaces for concurrent AI agents or feature branches:

| Concurrency Scale | Git (`git worktree add`) | Jujutsu (`jj workspace add`) | Draft (`dft dimension create`) | Draft Speedup vs. Git | Draft Speedup vs. `jj` |
|:---|:---:|:---:|:---:|:---:|:---:|
| **1 Workspace** | 171.98 ms | 265.06 ms | **120.15 ms** | **1.4x faster** | **2.2x faster** |
| **5 Workspaces** | 1,006.84 ms (201.4 ms/ws) | 1,774.35 ms (354.9 ms/ws) | **473.69 ms** (94.7 ms/ws) | **2.1x faster** | **3.7x faster** |
| **10 Workspaces** | 1,475.86 ms (147.6 ms/ws) | 3,529.03 ms (352.9 ms/ws) | **943.98 ms** (94.4 ms/ws) | **1.6x faster** | **3.7x faster** |

> **Why Draft scales faster with strict isolation**: Draft combines OS-native Copy-on-Write reflinks (`clonefile` with `CLONE_NOFOLLOW | CLONE_NOOWNERCOPY` on macOS APFS, `ioctl(FICLONE)` on Linux Btrfs/XFS/ZFS) with Rayon parallel traversal, zero-allocation fast-path `DaftIgnore` pruning, and atomic temp-dir publishing (`TempDirGuard` + `rename`) — ensuring partial failures leave zero orphaned workspaces and `target/`/`node_modules/`/`venv/` build caches are never duplicated.

---

##### 2. Disk Space Overhead & APFS Extent Sharing (`du -sk` vs. Physical CoW Extents)
Measuring workspace disk footprint across 1, 5, and 10 concurrent workspaces (1,000 tracked files) and the 10-agent OmniStack fullstack workload:

| Benchmark Workload | Git Worktrees | Jujutsu Workspaces | Draft Dimensions (APFS CoW) | Notes |
|:---|:---:|:---:|:---:|:---|
| **OmniStack 10-Agent Swarm Delta (`du -sk`)** | +1,600 KB | +2,816 KB | **+1,360 KB** | **Lowest disk delta of all 3** |
| **1,000-File Repo — 1 / 5 / 10 ws (`du -sk` logical)** | 4,132 / 20,660 / 41,320 KB | 4,112 / 20,560 / 41,120 KB | **4,116 / 20,580 / 41,160 KB (logical)** | APFS `clonefile` creates distinct inodes sharing physical extents (`0 KB` new data blocks on APFS pool until modified) |

> **Transparent APFS Accounting & No-Hardlink Safety**: On macOS APFS, `du -sk` reports logical block allocations per unique inode (so APFS `clonefile` reflinks appear at logical size in `du -sk` even though the underlying physical file extents on the APFS container are shared with **0 KB** additional physical data until Copy-on-Write occurs). Draft deliberately avoids auto-selecting POSIX hardlinks on non-reflink filesystems (ext4/tmpfs) so external editors and AI agents can never silently corrupt mainline or sibling dimensions through shared inodes.

---

##### 3. Resource Footprint & System Overhead (Darwin Kernel Telemetry)
Measuring process resource consumption during a commit operation on a 1,000-file repository via macOS Darwin kernel telemetry (`/usr/bin/time -l`):

| Telemetry Metric | Git (2.54.0) | Jujutsu (`jj` 0.45.1) | Draft (`dft` 0.2.3) | Draft vs. Jujutsu | Draft vs. Git |
|:---|:---:|:---:|:---:|:---:|:---:|
| **Peak RSS Memory** | **6.03 MB** | 24.41 MB | **9.48 MB** | **61.2% less memory** | Compact Rust footprint |
| **CPU Instructions Retired** | 231.0M | 295.7M | **109.8M** | **2.7x fewer instructions** | **2.1x fewer instructions** |
| **Context Switches** | **35** | 212 | **59** | **3.6x fewer switches** | Low scheduling overhead |

> **Architectural Efficiency**:
> - **Memory Footprint**: Jujutsu maintains a rich in-memory operation log and graph engine (~24.4 MB peak RSS). Draft's streaming SHA-256 CAS and stat-cached index maintain a tight **9.48 MB** peak memory footprint (61.2% lower than `jj`), with zero `unsafe` mmap (`SIGBUS`-free) and bounded allocation caps.
> - **CPU Instruction Efficiency**: Even with default SHA-256 read verification and atomic `fsync` writes enabled, Draft retires only **109.8M instructions — 2.1x fewer than Git and 2.7x fewer than Jujutsu**.

---

##### 4. Swarm Concurrency Under Load: 10 Autonomous AI Agents Committing Concurrently
Measuring multi-agent commit throughput when **10 autonomous worker processes** simultaneously modify files and commit in isolated workspaces (1,000 tracked files):

| Concurrency Metric | Git Worktrees | Jujutsu Workspaces | Draft Dimensions | Draft vs. `jj` | Lock Contention Errors |
|:---|:---:|:---:|:---:|:---:|:---:|
| **10 Parallel Commits (Wall Clock)** | **177.04 ms** | 484.19 ms | **239.71 ms** | **2.0x faster than `jj`** | **0 errors (all 3)** |
| **Average Commit Latency per Agent** | **144.62 ms** | 386.69 ms | **221.55 ms** | **1.7x faster than `jj`** | Independent per-dimension index |
| **Full-Stack OmniStack 10-Agent Cycle** | **0.460 s** | 1.248 s | **1.031 s** | **1.2x faster than `jj`** | Zero lock errors (see [`docs/BENCHMARK_RESULTS.md`](docs/BENCHMARK_RESULTS.md)) |

> **Durability vs. Raw Latency Trade-off**: Hardened Draft performs cryptographic SHA-256 verification on reads plus `fsync` + parent-directory `fsync` on atomic CAS/index/HEAD writes for crash safety, staying **2.0x faster than `jj`** under 10-agent concurrent commits while remaining within ~60 ms of Git's wall-clock commit latency.

---

##### 5. Conflict Handling & Proactive Foresight
| Capability | Git | Jujutsu (`jj`) | Draft (`dft`) |
|:---|:---|:---|:---|
| **Conflict Discovery Timing** | Post-merge (reactive) | Post-operation (recorded in commit) | **Pre-Merge Simulation (`dft foresee`)** (predictive) |
| **Foresight Simulation Speed (500 files)** | Not supported | Not supported | **38.85 ms** (lazy OID in-memory 3-way check) |
| **Foresight Simulation Speed (1,000 files)** | Not supported | Not supported | **65.80 ms** (lazy OID in-memory 3-way check) |
| **Cross-Agent Awareness** | None (workers blind to each other) | None (workspaces isolated) | **Live Hot-Zone Radar (`dft radar`)** |
| **Continuous Auto-Convergence** | Manual script | Manual rebase | **Native Daemon (`dft cronos`, WAL rollback + idempotent ticks)** |
| **Territory Boundaries** | None | None | **Advisory Claims (`dft claim`) & Hard Fences (`dft fence`)** |

---

#### 🧭 Deep Dive: Jujutsu vs. Draft Architectural Contrast

##### How Jujutsu Works (Human Ergonomics Focus)
Jujutsu is an exceptional modern DVCS for human software developers:
1. **The Working Copy is `@`**: Whenever you edit a file, `jj` automatically considers it part of the working-copy commit `@`. You never have to type `git add`.
2. **First-Class Conflicts**: If a rebase has conflicts, `jj` does not pause and leave your repository broken. Instead, it records the conflict directly inside the commit object, allowing you to switch tasks, push the conflicted branch for someone else to inspect, or resolve it whenever convenient.
3. **Operation Log**: Every action you perform appends an entry to `.jj/op_log`. If you make a mistake, `jj undo` rolls back the exact repository state instantly.

##### Where Jujutsu Meets Friction with AI Agent Swarms
When teams orchestrate **multiple concurrent AI coding agents** (e.g. 5–10 agents executing in parallel on the same codebase):
1. **Working Copy Monopoly**: Because `jj` links repository state to a single working copy commit `@`, concurrent agents modifying files in the same checkout will continuously mutate `@` out from under each other, creating cascading race conditions.
2. **Workspace Weight**: Scaling `jj` to multiple agents requires `jj workspace add`, which creates full copies of the working directory on disk (~20 MB per 1,000 files), consuming gigabytes of disk when scaled to dozens of ephemeral agent tasks.
3. **Blind Concurrency**: `jj` does not provide cross-workspace telemetry. If Agent A in `workspace-1` is refactoring `src/database.rs`, Agent B in `workspace-2` has no awareness of this until a subsequent merge or rebase.
4. **Post-Hoc Conflict Discovery**: Even though `jj` stores conflicts cleanly in commits, it discovers them *after* the commit or rebase has taken place. For autonomous agents running unattended in CI/CD, discovering conflicts post-hoc halts automated continuous delivery pipelines.

##### How Draft Solves the Swarm Concurrency Problem
Draft was specifically designed to bridge this gap without sacrificing Git compatibility:
1. **Fast CoW Dimensions**: Ephemeral agent workspaces are created in ~94–120 ms (1,000 files) using APFS/Btrfs copy-on-write reflinks with `DaftIgnore` cache pruning and zero shared-inode corruption.
2. **Lock-Free Parallel Commits**: Each dimension maintains its own independent staging index (`.dft/dimensions/<name>/index`) and ref pointer, allowing 10+ agents to commit simultaneously with zero lock contention.
3. **Proactive Collision Radar (`dft radar`)**: Agents check the real-time activity radar before writing code to see which files are currently being touched in other dimensions.
4. **Territory Leases (`dft claim`) & Fences (`dft fence`)**: Agents can lease file paths or place hard exclusionary barriers, guaranteeing that two agents will never collide on the same modules.
5. **In-Memory Conflict Foresight (`dft foresee`)**: Before attempting convergence, agents simulate a 3-way reconciliation in memory (in under 70ms) to guarantee that incoming changes integrate without conflicts.
6. **Continuous Autonomous Convergence (`dft cronos`)**: The background daemon continuously converges non-conflicting dimensions into mainline, keeping all timelines synchronized.

---

#### 🎯 Summary: When Should You Use Which?

- 🐙 **Choose Git** if:
  - You need universal compatibility with every GUI tool, IDE, code review platform, and CI runner on earth.
  - Your team consists of human developers following traditional branch-and-PR workflows.
- 🥋 **Choose Jujutsu (`jj`)** if:
  - You are a **human developer** looking for the best daily CLI ergonomics.
  - You want stacked diffs, anonymous branches, seamless rebasing without mid-operation pauses, and universal `jj undo`.
- 🌌 **Choose Draft (`dft`)** if:
  - You are running **autonomous AI coding agents or multi-agent swarms** (Google Antigravity, Claude Code, Cursor, AutoGen, CrewAI).
  - You need **parallel dimensions** created in milliseconds without disk bloat.
  - You require **real-time cross-branch collision radar**, territory claims, and **in-memory predictive merge foresight**.
  - You want to **develop locally with multiverse speed and still push clean standard commits upstream to GitHub**.

---

### 6. Orchestrating AI Agents with `SKILL.md`

Draft ships with a native, standardized agent skill definition located at [**`SKILL.md`**](SKILL.md). This file equips LLM coding agents (such as Google Antigravity, Claude Code, Cursor, GitHub Copilot, and custom autonomous swarms) with the exact operational protocol, commands, and safety invariants needed to collaborate concurrently in a Draft repository.

#### Why AI Agents Need `SKILL.md`
Traditional coding agents were designed around single-working-tree workflows: if multiple agents run concurrently in the same checkout, switching branches can interfere with uncommitted files from other agents. 

By reading [`SKILL.md`](SKILL.md), agents understand how to:
1. **Never work directly in `mainline`** during active feature development.
2. **Spawn instant isolated CoW dimensions** (`dft dimension create`) with zero disk bloat.
3. **Lease file paths** using advisory claims (`dft claim`) and respect boundary fences (`dft fence`).
4. **Sense concurrent edits** across the agent fleet using real-time radar (`dft radar --hot`).
5. **Communicate peer-to-peer** with other agents via asynchronous mailboxes (`dft agent send` / `dft agent read`).
6. **Pre-test 3-way merge viability** (`dft foresee`) before converging into mainline.

---

#### How to Equip Your AI Agents with `SKILL.md`

##### A. In Antigravity / Agentic IDEs
Draft's `SKILL.md` adheres to the open-standard agent skill manifest format with YAML frontmatter:
```markdown
---
name: draft-vcs
description: Operational guide and multi-agent protocol for Draft ('dft')...
---
```
- The IDE automatically discovers [`SKILL.md`](SKILL.md) in the workspace root.
- Agents automatically adopt the Draft multi-agent lifecycle when assigned coding tasks.

##### B. In Claude Code, Cursor, or Terminal Agent Prompts
Feed [`SKILL.md`](SKILL.md) directly into your agent's context or system prompt:
```bash
# Example invocation with Claude Code or terminal LLMs:
claude "Read SKILL.md and implement the JWT authentication module following the 8-step Draft agent protocol."
```
Or in Cursor / Copilot Chat:
> *"@SKILL.md Follow the Draft agent protocol: spawn an isolated dimension, claim `src/auth.rs`, implement the feature, run `dft foresee`, and converge back to mainline."*

##### C. Programmatic Multi-Agent Swarms (Python / TypeScript / Rust)
When orchestrating swarms with frameworks like CrewAI, LangGraph, or AutoGen, provide `SKILL.md` as the system instruction or tool reference:
```python
# Pass SKILL.md contents into the agent system prompt
with open("SKILL.md") as f:
    draft_skill_prompt = f.read()

agent_worker = Agent(
    role="Backend Engine Developer",
    system_prompt=f"You operate in a Draft VCS repository. Follow this protocol:\n{draft_skill_prompt}"
)
```

---

#### The 8-Step Autonomous Agent Lifecycle

Every agent interacting with Draft follows a structured lifecycle:

```
┌─────────────────────────────────────────────────────────────────┐
│ 1. Register:    dft agent register <id> --type ai               │
│ 2. Dimension:   dft dimension create <id>-<task_name>           │
│ 3. Radar:       dft radar --hot                                 │
│ 4. Claim:       dft claim <file_path>                           │
│ 5. Code & Save: dft add . && dft commit -m "feat: ..."          │
│ 6. Foresee:     dft foresee <dimension> mainline                │
│ 7. Converge:    dft converge <dimension> --into mainline        │
│ 8. Yield:       dft yield <file_path>                           │
└─────────────────────────────────────────────────────────────────┘
```

1. **Register**: The agent registers its worker identity and sends heartbeat pings:
   ```bash
   dft agent register agent-coder --type ai
   dft heartbeat agent-coder
   ```
2. **Dimension Creation**: Spawns an isolated CoW parallel workspace (single-segment safe identifier):
   ```bash
   dft dimension create agent-coder-auth-feature
   dft dimension enter agent-coder-auth-feature
   ```
3. **Radar Inspection**: Checks whether other dimensions or developers are modifying overlapping paths:
   ```bash
   dft radar --hot
   ```
4. **Territory Lease**: Acquires an advisory lock on target files to signal ownership:
   ```bash
   dft claim src/auth.rs
   ```
5. **Implement & Commit**: Makes changes and records isolated commits within its private dimension without affecting other workers:
   ```bash
   dft add src/auth.rs
   dft commit -m "feat(auth): add bearer token verification"
   ```
6. **Predictive Merge Foresight**: Runs an in-memory 3-way simulation (~39–66 ms) to verify conflict-free integration before convergence:
   ```bash
   dft foresee agent-coder-auth-feature mainline
   ```
7. **Convergence**: Reconciles the dimension back into `mainline` (always pass `--into`):
   ```bash
   dft dimension enter mainline
   dft converge agent-coder-auth-feature --into mainline
   ```
8. **Yield & Cleanup**: Releases file claims and tears down the ephemeral dimension:
   ```bash
   dft yield src/auth.rs
   dft dimension destroy agent-coder-auth-feature
   ```

---

#### Peer-to-Peer Agent Mailbox Protocol
Agents can coordinate directly without third-party message brokers using Draft's built-in file-backed mailboxes:
```bash
# Agent Alpha notifies Agent Beta about updated API types
dft agent send agent-beta "New user payload types committed to shared/types/user.rs"

# Agent Beta checks its incoming mailbox
dft agent read agent-beta
```

#### Real-World Verification: AetherDB Swarm
This exact protocol was verified in [`demos/agent_team_miniproject`](demos/agent_team_miniproject), where 3 autonomous AI agents concurrently built a persistent Key-Value database (WAL storage, API parser, and REPL CLI) in parallel dimensions and converged cleanly into mainline without merge conflicts.

---

### 7. Automated CI/CD & AI Agent Pipelines

Every Draft command supports structured `--json` output for automated tooling, CI runners (GitHub Actions, GitLab CI), and AI coding assistants:

```bash
# Get machine-readable status
dft status --json

# Run conflict prediction in CI
dft foresee dimension-a mainline --json

# Query radar telemetry in scripts
dft radar --json
```

#### Example GitHub Actions Workflow Step:
```yaml
- name: Verify Cross-Branch Convergence
  run: |
    dft dimension enter mainline
    dft foresee pr-branch mainline --json > conflict_report.json
    if grep -q '"has_conflicts": true' conflict_report.json; then
      echo "Convergence conflict detected before merge!"
      exit 1
    fi
```

---

### 8. Self-Hosting: DraftMultiverse Web & Remote Server

Draft includes a complete, self-hosted web platform and headless remote server (**DraftMultiverse**):

#### Launching the Web Platform
```bash
# Launch the DraftMultiverse Web GUI
dft ui --port 3333
```
Open **[http://127.0.0.1:3333](http://127.0.0.1:3333)** to access:
- **`<> Code`**: Interactive file tree, breadcrumbs, text blob inspector with line numbers, and markdown preview.
- **`⏱️ Commits`**: Commit history log with integrated Myers diff viewer (additions `+` green, deletions `-` red).
- **`🌌 Multiverse`**: Spacetime DAG canvas mapping concurrent parallel timelines.
- **`🔀 Convergence`**: PR-style dashboard for dry-run conflict checks, multi-branch collapse, and dimension convergence.
- **`📡 Radar & Territory`**: Heatmap HUD for hot zones, timeline divergence score, and file claims.
- **`🤖 Agent Fleet`**: AI and human agent roster with live heartbeats and direct mailboxes.
- **`⏰ Cronos Daemon`**: Background sync controls and continuous event log streamer.
- **`⚡ Terminal`**: Token-authenticated (`X-Draft-Token`) in-browser command console restricted to safe workspace commands, bound to `127.0.0.1` (`DFT_UI_HOST`) with strict `Host`/`Origin` and canonical path containment guards.

#### Security & OS-Safety Hardening
- **Authenticated Self-Hosted Server (`dft server`)**: Enforces PBKDF2-HMAC-SHA256 (100,000 iterations) password hashing, OS CSPRNG tokens, constant-time comparisons, random bootstrap admin password when `DFT_ADMIN_PASS` is unset, auth/authz on all write/delete/admin endpoints, SSRF & local-path blocking on migrations, strict ref-name validation, sandboxed `/raw/` CSP headers, bounded connection pools (max 64 concurrent), incremental HTTP body/chunk caps, and non-root Docker execution (`USER dft:dft`).
- **Safe OS & Storage Primitives**: Strict single-segment identifier validation, symlink-safe worktree writes (`O_NOFOLLOW`/unlink-first), PID-verified `flock` daemon liveness (never signals `pid <= 1`, negative PIDs, or recycled OS PIDs), fail-closed GC, linear-space Myers diff (`O(N + M)` RAM), 256 MiB zlib/object caps, and zero `unsafe` mmap.

#### Setting up a Self-Hosted Remote Server (`DraftMultiverse`)
```bash
# 1. Initialize a bare server repository on your server or local disk
mkdir -p /path/to/DraftMultiverse
dft init --bare /path/to/DraftMultiverse

# 2. Add as remote origin in your working project
dft remote add origin /path/to/DraftMultiverse

# 3. Deploy and synchronize all dimensions
dft push origin mainline
dft push origin agent-quantum
```

---

## 📋 Comprehensive Command Matrix

### Layer 1: Core VCS Commands (Git Equivalent)
| Command | Git Analog | Description |
|:---|:---|:---|
| `dft init` | `git init` | Initialize a new repository (`.dft/`) |
| `dft clone` | `git clone` | Clone a repository into a new workspace |
| `dft config` | `git config` | Query or modify configuration settings |
| `dft add` | `git add` | Stage file content changes into binary index |
| `dft status` | `git status` | Reconcile HEAD tree, Index, and Working Tree |
| `dft commit` | `git commit` | Record staged changes as an immutable commit |
| `dft reset` | `git reset` | Reset current HEAD pointer (soft, mixed, hard) |
| `dft restore` | `git restore` | Restore working directory or staged index files |
| `dft rm` / `dft mv` | `git rm` / `git mv` | Delete or move/rename tracked files |
| `dft stash` | `git stash` | Safely shelve dirty uncommitted changes |
| `dft branch` | `git branch` | Create, list, or delete branches |
| `dft checkout` / `dft switch` | `git checkout` / `git switch` | Switch active branch or restore file revisions |
| `dft merge` | `git merge` | Join development histories via 3-way tree merge |
| `dft rebase` | `git rebase` | Replay commits onto a new base tip |
| `dft cherry-pick` | `git cherry-pick` | Apply specific commit diffs to the current branch |
| `dft tag` | `git tag` | Create or verify lightweight/annotated tags |
| `dft log` | `git log` | Traverse and format commit DAG history |
| `dft diff` | `git diff` | Myers differential analysis across trees/blobs |
| `dft show` | `git show` | Pretty-print commits, trees, blobs, or tags |
| `dft blame` | `git blame` | Line-by-line commit authorship provenance |
| `dft grep` | `git grep` | Fast regex pattern matching across tracked files |
| `dft bisect` | `git bisect` | Binary search regression finder |
| `dft reflog` | `git reflog` | Audit append-only reference transaction history |
| `dft gc` / `dft fsck` | `git gc` / `git fsck` | Object pruning, repacking, and integrity verification |

### Layer 2: Draft Multiverse Commands (Exclusive Capabilities)
| Command | Subsystem | Description |
|:---|:---|:---|
| `dft dimension create <name>` | Parallel Workspace | Fast APFS/Btrfs CoW workspace creation with `DaftIgnore` pruning |
| `dft dimension list` | Parallel Workspace | List active parallel dimensions and sync state |
| `dft dimension enter <name>` | Parallel Workspace | Shift active shell context to another dimension |
| `dft dimension destroy <name>`| Parallel Workspace | Tear down dimension while preserving CAS objects |
| `dft snapshot` | Workspace Snapshot | Capture immutable point-in-time state across dimensions |
| `dft observe <dim> [path]` | Non-destructive Inspection | Read another dimension's state, diff, log, or status without checkout |
| `dft radar [--hot] [--watch]` | Real-Time Telemetry | Detect concurrently edited files, hot zones, and stream live events |
| `dft foresee <dim1> <dim2>` | Predictive Merge | Simulate 3-way tree reconciliation in memory before merging |
| `dft overlap <dim1> <dim2>` | Collision Analysis | Inspect file and line-range overlap between two dimensions |
| `dft entropy [dim1] [dim2]` | Divergence Metric | Compute weighted divergence score $H(D_1, D_2) \in [0.0, 1.0]$ across dimensions |
| `dft claim <path> [--ttl]` | Territory Protocol | Acquire advisory or `--exclusive` file lease with TTL and `--agent` |
| `dft yield [<path> \| --all]` | Territory Protocol | Release an active territory claim or `--all` claims |
| `dft fence <path> [--unfence]`| Territory Protocol | Erect or remove hard modification barriers across dimensions |
| `dft collapse` | Convergence Engine | Reconcile all active parallel dimensions back into mainline |
| `dft converge <d1> --into <target>` | Convergence Engine | Multi-head 3-way reconciliation of specific dimensions |
| `dft cascade <d1> --to <d2>`| Convergence Engine | Propagate updates down a chain of dependent dimensions |
| `dft weave <d1> <d2>` | Convergence Engine | Interleave commits in causal-chronological vector order |
| `dft splice <dim> <range>` | Convergence Engine | Transplant a commit slice between dimensions |
| `dft entangle <d1> <d2>` | Entanglement Engine | Continuous bi-directional file auto-synchronization rule |
| `dft cronos start/stop/log` | Background Sync | Autonomous background 3-way convergence daemon |
| `dft agent register/list/info`| Multi-Agent Swarm | Register AI/human worker identities, roles, and inspect metadata |
| `dft agent send/read/mark-read`| Multi-Agent Swarm | Asynchronous Maildir-style agent communication queue |
| `dft heartbeat` | Multi-Agent Swarm | Agent liveness monitor to prevent abandoned locks |
| `dft timeline` | DAG Visualizer | Export spacetime DAG in ASCII, SVG, DOT, or JSON |
| `dft ui [--port 3333]` | Web Platform | Launch the DraftMultiverse self-hosted web platform |
| `dft remote / push / pull` | Decentralized Sync | Synchronize with headless DraftMultiverse remotes |
| `dft bundle` | Portable Archives | Create, verify, list-heads, and unbundle binary CAS archives |
| `dft export / import / compat`| Git Interoperability | Bidirectional Git tree export/import and SHA-256 $\leftrightarrow$ Git hash lookup |

---

## 🤝 Contributing & Community

Draft is an open-source project welcoming developers, systems programmers, and AI researchers. Please see [CONTRIBUTING.md](CONTRIBUTING.md) for architecture guidelines, coding standards, and pull request checklists.

### Development Workflow
```bash
# Run the complete test suite across all crates
cargo test --workspace

# Run the 169-test E2E CLI suite
cargo test --test tier1_runner

# Run targeted stress and adversarial tests
cargo test -p daft-core
cargo test -p daft-awareness

# Code formatting & linting
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

---

## 📜 License

Draft is licensed under the **GNU General Public License v2.0 (GPL v2)** — the same license that has preserved the freedom of Git and the Linux kernel for decades. See [LICENSE](LICENSE) for details.
