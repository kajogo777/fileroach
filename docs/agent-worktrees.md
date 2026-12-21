# Sync agent worktrees

An orchestrator can give each task its own branch and checkout, run agents on separate machines, then review and combine their changes. Keep one Fileroach root pair per task so the agent can edit and test remotely while its uncommitted files are available locally. Git keeps the branch history and handles merges. [Codex worktree workflows](https://developers.openai.com/blog/mastering-codex-remote-for-engineering) · [Parallel Copilot worktrees](https://docs.github.com/en/copilot/how-tos/github-copilot-app/agent-sessions)

| Workflow | What to pair | How work returns |
| --- | --- | --- |
| Hand off a dirty local checkout to a remote agent | That checkout and a fresh remote worktree initialized at its exact `HEAD` | Review incoming edits with local `git diff` while the agent works. |
| Run several agents on the same repository | One local worktree and one remote worktree for each task. Give each pair a distinct root name. | Flush each task independently. Review its branch or worktree before applying changes to an integration branch. |
| Run tests or builds on remote compute | A source root with `direction = "send"` and a separate output root with `direction = "receive"` on the local side | Inspect logs, test results, or artifacts locally without adding them to the agent branch. |

## Prepare the remote checkout

Have the orchestrator record the local branch and commit with `git branch --show-current` and `git rev-parse HEAD`. Fetch that commit into a checkout or bare repository on the remote machine. A Git bundle can transfer a local-only commit through your usual authenticated provisioning channel. A worktree's `.git` file links to the repository that created it. Git creates a valid link and index for each remote checkout. [Git worktree layout](https://git-scm.com/docs/git-worktree#_details) · [Git bundles](https://git-scm.com/docs/git-bundle)

For a source with WIP, leave the remote worktree empty when creating it. Run these commands on the remote machine after setting the variables to the provisioned repo, intended worktree path, new branch, and exact base commit.

```bash
git -C "$repo" worktree add --no-checkout -b "$branch" "$worktree" "$base_commit"
git -C "$worktree" read-tree HEAD
```

The index now records the base while the files arrive from the source. This preserves WIP deletions and avoids an initial conflict between an edited source file and a freshly checked-out remote copy. Keep `.git` in the root's `ignore` list so each checkout keeps its own worktree link, index, and staged selections. Bootstrapping adds this rule automatically. Pair the two directories and wait for a live checkpoint with `fileroach drain --root NAME` on the agent before starting work. For two clean checkouts at the same commit, start sync and flush before either side edits.

Keep the sync config outside the task checkouts. Fileroach adds a private `.fileroach/.gitignore` on each peer so ordinary Git staging skips recovery files. For files already tracked, run `git rm -r --cached -- .fileroach/` in the checkout and review the staged removal. This keeps the recovery files on disk.

## Survive a sandbox timeout

Configure an [encrypted inbox](cli.md#offline-delivery) on the laptop. While connected, check the sandbox's `fileroach status` for the remaining grant lifetime. Leave sync running inside the sandbox independently of your laptop. Have the orchestrator stop writers and run `fileroach flush --root NAME` in the sandbox before teardown. After reconnecting, run `fileroach drain --root NAME` on the laptop before review. The last edits before a hard timeout can be lost if they never reached a peer or inbox.

## Hand off and consolidate

1. Let each agent finish writing, then flush its root. Keep mirrored roots and artifact roots in disjoint directories.
2. Review `git status` and `git diff` in the task's checkout. Commit the result on one side, or fetch the task branch if the agent already committed. Use Git's normal merge, cherry-pick, or pull request workflow from a separate integration checkout.
3. Stop syncing the pair before switching either checkout to a different branch or rebasing it. A checkout can rewrite many working files at once, and live sync will treat those writes as file changes.

Use Fileroach's conflict commands for simultaneous edits to a single shared root. Use Git to reconcile changes from different task branches, including semantic conflicts between edits to different files.
