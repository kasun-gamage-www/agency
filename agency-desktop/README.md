# Agency Desktop

A native desktop app (Rust + egui) for managing several git repositories as multi-repo **projects**.

## Features

- **Workspace**: add repositories with a folder picker (multi-select), or scan a folder to add every repo found up to two levels deep.
- **Projects**: create, rename and delete projects, and tick which repositories belong to each. A repository can be in more than one project.
- **Project overview**: shows each repo's branch, ahead/behind count against its upstream, and number of changed files. Fetch, pull or push all repos at once, or one at a time.
- **History**: commit graph across all branches or the current one, with filtering by message, author, hash or ref. Click a commit to see the full `git show` with a coloured diff. Right-click to copy its hash or check it out.
- **Changes**: staged and unstaged file lists with per-file diffs. You can stage or unstage one file or all of them, discard changes (asks first), and commit or amend.
- **Branches**: check out local or remote branches (remote ones get a tracking branch), create a branch, merge into the current branch, and delete a branch. Stash, then apply, pop or drop stashes.
- **Worktrees**: **New worktree…** on a project (or in its **⋯** menu in the sidebar) creates one new branch as a `git worktree` in every repository you tick, at `<location>/<name>/<repo>`. A project with a single repository (a monorepo) shows no picker, and **New worktree…** in a repository's context menu or page header does the same for just that repository. The location defaults to a `z-work-trees` folder beside the repositories; you can change it per project, pick it with **Browse…**, or **Save as default** for every project. A relative location is resolved against each repository's parent folder, an absolute one is used as given. Optionally choose a start point (branch, tag or commit; blank uses each repository's current HEAD, and **Use `<branch>`** fills in the project's working branch), tick **Fetch first** to fetch before creating, and have the new worktrees added to the workspace as a new project named `<project> – <name>` (or `<repo> – <name>`), which is then opened; if that project already exists, they join it. The branch never tracks its start point, so the first push publishes it as `origin/<name>`. Each repository reports to the Activity panel on its own, and a toast sums up the batch ("Created 3 of 4 worktrees"); one that fails doesn't stop the others. Each repository shows the branch it is on, in yellow if that isn't the working branch, and is ruled out up front if the branch or folder already exists. Mark a repository **always** to include it in every new worktree of the project; once one is marked, only the marked ones start ticked.
- **Working branch**: the branch a project's worktrees are synced onto and merged into. Set it from the project's **⋯** menu, or with **Change…** on a worktree project's overview. Projects made by **New worktree…** follow the setting of the project they came from until they are given their own.
- **Sync, merge and remove worktrees** across repositories, from a branch in the Graph, a worktree project's overview, or the **Worktree** menu on a worktree's page. Each opens a table of what would happen, with the repositories that can't be done ruled out and the reason shown. Every repository is checked again just before it is changed, and one that fails doesn't stop the others.
  - **Sync…** commits every change, then rebases onto the working branch. The commit message can be given per repository or for all; blank uses the branch name (`pdf-sections` becomes `Pdf Sections`, then `Pdf Sections 2`). Nothing is pushed. If the branch was already pushed, **Force push…** then replaces the remote branch, but only if nobody else has pushed to it since.
  - **Merge…** merges the committed work into the working branch, in the checkout that already has that branch, or by switching the main checkout to it. Both checkouts must be clean. Repositories where conflicts are predicted (needs git 2.38 or later) start unticked.
  - **Remove…** deletes the worktree folders and, if ticked, the branches that are merged into the working branch. Worktrees with uncommitted changes and locked worktrees are refused, and unmerged branches are kept. Ignored files in the folders, such as `.env`, are deleted too.
- **Conflicts**: a rebase, merge, cherry-pick or revert that stopped is marked in the sidebar, and the repository's page shows a banner with **Continue** and **Abort…**. Fix the files, stage them in **Changes**, then continue.
- **Project graph**: **Graph** (beside Overview and Board) draws each repository's main checkout as the root node and every worktree branch as a node growing from it. A branch checked out as a worktree in several repositories is one node listing each of them with changed files and commits ahead/behind the project's working branch (or the main checkout's branch, if none is set); detached and locked worktrees are marked. Worktrees whose folder is gone are hidden until you tick **missing**, and **Prune missing…** clears git's records of them. Click a repository to open that worktree, or right-click it for its terminal or folder. Drag to pan, scroll or pinch to zoom, **Fit view** to show everything; the graph refreshes after worktrees are created, synced, merged or removed.
- **Project boards**: every project has an agile board, opened from **Board** under the project in the sidebar.
  - **Board view**: kanban columns of ticket cards. Drag cards between and within columns, and drag column headers to reorder them. Columns can be collapsed.
  - **List view**: a table you can sort and group (by status, priority, type or assignee). Edit status, priority and title inline. Ctrl+click or Ctrl+A to select rows, then move, re-prioritise, retype, label, archive or delete them together.
  - **Tickets** have a key (e.g. `AD-12`), title, Markdown description, type, priority, assignee, estimate, due date, labels, checklist, comments, linked branches and commits, and an activity history. Click a card to edit it in the side panel; click a checklist item's text to edit it. Field edits are saved when you switch tickets, and unsaved description, comment or checklist text asks before it is discarded.
  - **Columns** are customisable in **⚙ Settings** or from each column's ⋯ menu. You can add, rename, recolour, reorder, archive or delete them; set WIP limits; mark "done" columns; and change the ticket key prefix and manage labels.
  - **Search and filters**: full-text search (Ctrl+F or `/`) plus filter chips for labels, priority, type, assignee and overdue tickets, in both views.
  - **Git**: branches and commits that mention a ticket key are linked to that ticket automatically, when the board opens or on **🔀 Sync git**. **Create branch** in the ticket panel makes and checks out `AD-12-short-title`. Click a link to open it in the repo view.
  - **Undo** (Ctrl+Z, or the toast's Undo button) covers creating, moving, editing, labelling, archiving and deleting tickets, removing checklist items, and bulk changes.
  - **Keyboard shortcuts**:
    - `N`: new ticket
    - `V`: switch views
    - `J`/`K`: next or previous ticket
    - `Delete`: delete the open ticket
    - `F5`: refresh
    - `?`: list all shortcuts
  - Each project's view mode, collapsed columns, filter chips, and list sorting and grouping are remembered between sessions. Search runs after a short pause in typing, or on Enter.
- **Responsive**: opening a repository or board, and every git operation (fetch, pull, push, stage, commit, checkout, merge, branch, stash), runs on a background thread with a spinner, so the UI never freezes. One operation runs at a time per repository.
- **Feedback**: toasts in the bottom-right corner say what each action did. Errors stay longer and link to their full output in the **Activity** panel, whose button counts failures you haven't seen. Deleting an unmerged branch offers **Force delete**.
- **Dialogs** are modal: Esc cancels, Enter confirms, and the confirm button names the action (red only when data is lost).
- **Navigation**: the app reopens the page that was open last. A repository opened from a project shows a link back to it. Ctrl+Enter commits from the message box. The terminal takes focus when clicked; Shift+Esc or Ctrl+Tab leaves it.
- **Light and dark themes** follow the system setting, with status colours tuned for each.

The app runs the `git` CLI you already have installed, so your existing credentials, SSH keys and config are used. `git` must be on `PATH`.

## Run

```sh
cargo run --release
```

## Test

```sh
cargo test
```

The git tests create throwaway repositories in the temp directory and run every git operation the app uses. `worktrees_from_create_to_remove` runs the whole app headlessly and clicks through create, sync, resolve a conflict, force push, merge and remove. The board tests use an in-memory database. `large_board_renders_in_both_views` renders a 1000-ticket board headlessly. Run `cargo test --release large_board -- --nocapture` to see its timings.

## Data

Projects and the repository list are saved to `%APPDATA%\agency-desktop\workspace.json` on Windows (`~/.config/agency-desktop/` on Linux, `~/Library/Application Support/agency-desktop/` on macOS), along with the default worktree location (`worktree_root`) and any per-project override. Saves are atomic. If the file cannot be read, a copy is kept as `workspace.json.corrupt-<timestamp>` before the app starts with an empty workspace.

Project boards (columns, tickets, labels, checklists, comments, activity) are stored in a SQLite database, `agency.db`, in the same folder. Its schema is upgraded automatically on start.

Set `AGENCY_DESKTOP_DATA` to a folder to keep all of this there instead, for example to try the app without touching your own workspace.

## Layout

| File | Purpose |
| --- | --- |
| `src/main.rs` | Window setup |
| `src/app.rs` | UI. Widgets emit `Action`s, which are applied after each frame |
| `src/git.rs` | Wrappers and output parsers for the git CLI, plus tests |
| `src/store.rs` | Saving and loading projects and the repository list |
| `src/db.rs` | SQLite storage for project boards, with schema migrations and tests |
| `src/board.rs` | Board state, undo, shortcuts and the kanban view. Emits `BoardAction`s |
| `src/ticket_list.rs` | List view: sorting, grouping, inline edits and bulk actions |
| `src/ticket_panel.rs` | Ticket side panel |
| `src/columns.rs` | Column menus, board settings and label management |
| `src/filter.rs` | Search box and filter chips |
| `src/worktree.rs` | New-worktree dialog, branch-name validation and destination path helpers, with tests |
| `src/worktree_ops.rs` | Sync, merge and remove worktrees: the checks, the git steps and the dialog, with tests. Emits `TreeOpAction`s |
| `src/theme.rs` | Light and dark colour palette, fonts and spacing |
| `src/toast.rs` | Toast notifications |
| `src/widgets.rs` | Shared modal dialogs, empty states and banners |
| `src/worktree_graph.rs` | Project Graph: loads worktrees, groups them by branch, lays out and draws the nodes. Emits `GraphAction`s |
