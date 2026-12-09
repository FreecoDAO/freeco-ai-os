# FreEco Teams: final plan (rev. 2)

This plan replaces the rejected "Starnet" picture page with **FreEco Teams**, a working module where agents and people work as productive teams.

**How it was put together**
- The base is the highest-scoring design, "owner-workflow-first" (115 points).
- Ideas the judges named are grafted in from "engine-and-runtime-first" and "incremental-delivery-first".
- Every judge flaw and every critic gap from the previous draft is fixed. Section 0 lists the fixes.

**Evidence rules**
- **FACT** means the code was seen. Paths are relative to `/workspace/threads/post-merge` unless marked otherwise.
- **INTERPRETATION** means a judgement.
- **NOT VERIFIED** means nobody checked it.
- Nothing was built, run or changed, and no cargo command was used.

**Re-checked read-only in this pass (FACT):**
- `task_queue` base columns, including `status`, are at migration.rs:161-172. `title`, `description`, `assigned_to`, `created_by` and `result` were added by migrate_v2 (migration.rs:229-236).
- The claim reads `status='pending' AND (assigned_to=?1 OR assigned_to='')` and sets `status='in_progress'` (substrate.rs:669-702).
- A "Teams" nav entry already exists at index_body.html:175-177. A Projects entry is at :172-174.
- `projects.js` calls `/api/org/projects`, `/companies`, `/overview`, `/teams` and `/teams/{id}/run` (projects.js:65-68, :115, :139, :230, :246, :289, :302).
- `comms.js` reads `/api/comms/events` and `/events/stream` and posts `/api/comms/send` and `/task` (comms.js:27-42, :169, :195).
- `UserRole` is Viewer=0, Kid=1, User=2, Admin=3, Owner=4. Kid "may chat (with a kid-safe agent); no config, spawn, kill or billing" (freeco-types/src/auth.rs:15-39).
- `/api/system/freeze` is POST freeze / DELETE unfreeze (server.rs:866-869). It is not team work, so the middleware puts it under `Action::ChangeSystem` (middleware.rs:211-231). The role that action requires was NOT read.
- `is_team_work` covers only members and tasks (middleware.rs:238-253).
- A WASM agent gets `timeout_secs: Some(30)` and `fuel = max_cpu_time_ms * 100_000` (kernel.rs:3646-3652).
- The host-call list is time_now, fs_read/write/list, net_fetch, shell_exec, env_read, kv_get/set, agent_send and agent_spawn (host_functions.rs:20-45). There is no LLM call.
- The chat side panel tabs are Files, Changes, Artifacts, Terminal, Browser, Background, Run, Context and Archive (index_body.html:1818-1820).
- Disk: the Windows host `C:` has **19 GB free of 237 GB (93% used)** (`df` on /c, measured now). Inside the container the data mount reports 895 GB free of a 1007 GB virtual disk. INTERPRETATION: that figure is misleading, because the WSL virtual disk lives on C: and grows into it.

---

## 0. What changed from the previous draft

| Gap | Fix |
|---|---|
| New `state`/`assignee`/`title` columns would duplicate `status`/`assigned_to`/`title` | Section 4: the existing `status` and `assigned_to` stay the single source. Three status values are added. No parallel columns. |
| Two "Teams" nav entries | The Starnet nav rows are **removed**. The existing `#teams` entry (index_body.html:175-177) becomes the hub. |
| Projects had no screen | `projects.js` is adapted into an Org and Projects screen with project jobs, deliverables and spend (section 7). New project endpoints are added. |
| No company-level view | Company overview, company switcher, and moving a team between companies (section 7). |
| Kid role missing | Access matrix covers Kid (section 9). |
| E-STOP release role unclear | POST and DELETE on `/api/system/estop` and `/api/system/freeze` are pinned to Admin by a middleware test plus a handler check (section 9). |
| One build vs CI vs release label | A sequenced integration-branch plan (section 11). |
| No fate for projects.js, live.js, comms.js | Given explicitly (section 10). |
| No disk numbers | 19 GB free measured. A concrete guard threshold, and a backup budget (sections 8, 11, 12). |
| No live-test budget | A $2 test cap plus mock-provider tests in every engine PR (section 11). |
| stationcommands not listed | Added to the section 3 table. |

---

## 1. What FreEco Teams is

FreEco Teams is where you run your organization with agents and people working as teams. It is not a picture.

**A normal day:**
1. **Set up once.**
   - Create a company, its projects and its teams.
   - Build a team from a template (for example Marketing: lead, researcher, writer, reviewer) or by hand.
   - Put agents in the seats and invite people with a role.
   - Each team gets a daily budget and a limit on how many agents work at once.
2. **Start a job.**
   - Press **+ -> New job** and choose the team and, optionally, the project.
   - Write the goal, set a due date and say what "done" means.
   - The team lead proposes a plan: tasks, who does each one, and which tasks wait for others.
   - You approve it, edit it or send it back. Plan mode is on by default.
3. **Watch the team work.**
   - The live to-do list ticks off tasks.
   - The Floor shows each seat as a desk. A task is a box at its worker's desk, and an arrow is a real hand-off.
   - Nothing moves unless the engine recorded an event.
   - Click a worker to open **the agent's computer** (files, terminal, browser, live tool calls) in a split view.
4. **Talk to the team.**
   - Each team and each job has a group thread for agents and people.
   - `@writer make it shorter` goes to that agent's current work.
   - Questions, approval requests, hand-offs and finished work appear as cards with buttons.
5. **Approve.** When an agent needs a yes, the card says what it wants to do and why, with Approve and Reject. The same card shows in three places: the thread, the Floor (red "!") and **Needs you**.
6. **Receive deliverables.** Finished work arrives as a deliverable. You accept it or send it back for rework. A job is delivered only when a person accepts it.
7. **Schedules.** Recurring work (a Monday stand-up, a weekly report) runs on its own. Each run is a normal job that you can see, cost and stop.
8. **Stop.** Every team has Pause and Halt. A global **E-STOP** stops every run at once and stays on after a restart until an admin releases it.

**Ground rules**
- Everyone sees only what they are allowed to see. The server enforces this.
- Everything runs locally: SQLite inside the daemon, and models only through OmniRoute (Claude -> Novita -> NVIDIA).
- Accents use FreEco greens only: #68F000, #70E810, #18B810.
- The dashboard stays Alpine.js.
- No "Starnet" name appears in the product.

---

## 2. The current Starnet module and why it is replaced

**FACT:**
- `crates/freeco-api/static/js/pages/starnet.js` (598 lines) paints a canvas. Teams are rooms, and agents are desks with one of 6 pixel characters.
- It polls `GET /api/starnet/state` every 2 s (starnet.js:33, :514-528; route at server.rs:675-679; handler at live_routes.rs:116-335). That endpoint reshapes data FreEco already has: registry agents, the ActivityTracker snapshot, the count of pending approvals, org teams and in-progress task titles.
- The only actions are:
  - open an agent's chat (starnet.js:103-114; agents.js:545-549);
  - zoom;
  - pause polling.
- Nothing assigns, creates, approves, messages or delivers anything. The red "!" links nowhere.
- From the Starnet repo it took only 40 MIT PNG sprites (static/starnet/, webchat.rs:176-358).
- ROADMAP.md:903-915 says "not yet built or watched live", and docs/feature-register.md:129 marks it partial.
- It leaks team names and projects to scoped users (live_routes.rs:189-194, test :601), although the comment at :322 says those teams are dropped.

**INTERPRETATION:** it is a decorated copy of the Live page's status lights. It took Starnet's skin and left out the factory: work items, group comms, inline consent, deliverables and commands.

**KEEP (moved into FreEco Teams):**
- The aggregation logic and `activity_row` (live_routes.rs:21-54), plus the 8 unit tests (live_routes.rs:503-680). They become the per-team, access-filtered `GET /api/teams/{id}/snapshot`.
- The ActivityTracker feed (kernel.rs:1494-1498; freeco-kernel-runtime/src/activity.rs).
- The theme palette with its MutationObserver repaint, and the reduced-motion handling (starnet.js:116-143, :450, :492-504).
- The accessible-list pattern (components.css:4126-4172).
- The compiled-in, path-safe asset pattern (webchat.rs:176-358, :525-604).

**DELETE:**
- starnet.js and the #starnet section (index_body.html:695-741).
- The **Starnet nav rows** (index_body.html:168-170 and mobile :351-353). These are removed, not renamed, because `#teams` already exists at :175-177.
- The `starnet` palette and `validPages` entries (app.js:499, :617). `teams` is already in validPages.
- `GET /api/starnet/state` and its docs (docs/api-reference.md:821-856).
- `test_starnet_state_seats_every_agent` (tests/api_integration_test.rs:399-445), which moves to the snapshot test.
- By default (decision 6): the 40 sprites, `STARNET_FILES` and `GET /starnet/{name}` (server.rs:195). If you keep them, they move to `static/teams-art/` with THIRD_PARTY_NOTICES.md intact, because the MIT licence requires the notice.
- CHANGELOG.md:265-273, ROADMAP.md:903-915 and feature-register.md:129 are rewritten to record the replacement.

---

## 3. What the Starnet repo teaches

Starnet is read-only reference (`/workspace/untrusted/starnet/src`). Nothing from it is run, vendored or imported. Only CODE_MAP.md, docs/BRAIN.md, CONVEYOR.md, shared/events.js and module headers were read. **The full module implementations were NOT read.**

| Starnet mechanic (reference) | FreEco Teams form |
|---|---|
| Boxes ride belts only for real work (frontend/app/CONVEYOR.md) | Floor boxes move only on `task.assigned`, `handoff.*` and `task.submitted` events |
| Lead splits work; only the worker's final message returns (sidecar/tools/builtin/orchestration.js header) | Lead plans and the dispatcher hands tasks out. Dependency outputs are passed as summaries plus deliverable paths. |
| Group chat with backend-owned membership, dispatch and transcript (frontend/app/group-chat.js:1, sidecar/group-sessions.js) | Team and job threads. The server owns membership and delivery. |
| **Station commands: agent tools drive the station and report outcomes (frontend/app/stationcommands.js:1-12)** | **Adopted as a concept.** Agents change team state only through typed tools (`team_plan_submit`, `task_submit`, `team_post`, `team_ask`, `team_report`). Each tool returns an explicit outcome and writes an event. The station-building and furniture commands are dropped. |
| Inline consent `permission.prompt` / `permission.response` (shared/events.js:147-159) | Approval cards in the thread, on the Floor and in Needs you |
| Deliverables (frontend/app/deliverables.js) | A Deliverable entity that a person accepts or sends back |
| "Shipped" only by a human turn-in (workstreams.js header) | Only a person moves a job from review to delivered |
| Ask before acting; writes refused until proceed (BRAIN.md, task-context elicitation) | `team_ask` (at most 2 questions), plus a host gate that refuses write and execute tools while a job is planning |
| A $25/day soft spend rail with one-click resume (BRAIN.md) | Job, team and day caps; pause with one-click Resume |
| Admission gate, halt, run journal, idempotency ledger (sidecar/concurrency.js, halt.js, run-journal.js, idempotency-ledger.js) | Gate, persisted E-STOP, `run_steps`, `op_ledger` |
| A frozen event contract (shared/events.js:1-5, :24-262) | `TeamEvent` v1, additive only, with names kept close to Starnet's |
| "The UI never asserts anything the harness can't prove" (BRAIN.md) | Every pixel and number comes from a snapshot or an event |

**Dropped** because they do not help get work done:
- crew levels and XP, recruit skins, station building and furniture, the walking hero;
- the cargo colour economy, quests and life goals;
- world.js and worldmodel.js, the Node sidecar, the Tauri shell.

Workstream stations with WIP limits are postponed.

---

## 4. Domain model

**Storage:** the existing SQLite memory DB, already in WAL mode (substrate.rs:62). There is one additive, idempotent migration, `migrate_v17` (the schema is at v16). It uses `column_exists` as v16 does (migration.rs:929-963). New rows carry `tenant_id`, as in v14 (migration.rs:775-877).

**Existing entities, extended:**
- **Company** (`companies`, migration.rs:434-441; org.rs:17-24). New columns: `mission`, `timezone` (default `Europe/Zurich`), `budget_usd_day NULL`.
- **Project** (`projects`, migration.rs:443-453). New columns: `goal`, `due_at`, `success_criteria`. Status values: planning, active, on_hold, delivered, archived.
- **Team** (`teams`, migration.rs:455-464; `company_id` added in v16). New columns:
  - `purpose`
  - `lead_agent_id NULL` (today the lead is inferred by `team_lead()`, kernel.rs:2640-2660)
  - `autonomy`: ask_each_step | approve_plan | auto, default approve_plan
  - `max_parallel_runs`, default 2
  - `budget_usd_day NULL`, `working_hours NULL`
  - `state`: active | paused | halted | archived
- **Seats:**
  - Agents: `team_members(team_id, agent_id, role)` (migration.rs:468-475). New columns: `function`, `capacity`.
  - People: `team_people(team_id, username, role viewer|member|lead)` (migration.rs:946-955; org/people.rs:20-31).
  - The API returns one seat list: `{kind: agent|person|wasm, id, name, team_role, function, status}`.

**Canonical work table: `task_queue`. It is extended, never duplicated.**

FACT: the board, `task_post_on_board` (substrate.rs:588, INSERT at :631) and the claim lock (substrate.rs:649-702) all use `task_queue`. The `tasks` table (migration.rs:700-747) has no reader or writer in `crates/`. It is left untouched and marked deprecated in docs.

These **existing** columns stay the single source of truth:

| Concept | Existing column (FACT) | Values |
|---|---|---|
| Task state | `status` (migration.rs:166) | Kept: `pending` (todo), `in_progress` (doing), `review`, `completed` (done). **Added values:** `blocked`, `failed`, `cancelled`. |
| Assignee | `assigned_to` (migrate_v2, migration.rs:235) | `agent:<id>`, `user:<name>`, or `''` (anyone). Bare agent ids in old rows are read as `agent:<id>`, so no data rewrite is needed. |
| Title / description / creator / result | `title`, `description`, `created_by`, `result` (migration.rs:233-236) | unchanged |
| Team / dependencies | `team_id`, `blocked_by` (v15, migration.rs:890-907) | unchanged |

- **"Ready" is derived, not stored.** It means `status='pending'` and every `blocked_by` entry is completed. This is the same rule the existing claim and release code applies (substrate.rs:672, :794).
- The board's 4 columns therefore keep working unchanged. Blocked and failed show as a badge on the todo column.
- Every code path that writes `status` goes through one TeamStore transition function, so no second writer appears.

**New columns on `task_queue` (only these):**
- `job_id`, `project_id`, `parent_id`
- `acceptance`
- `kind`: work | review | question | rework
- `attempt`, `max_attempts` (default 2)
- `cost_usd`, `last_run_id`
- `board_rank`
- `version`, for optimistic concurrency on drag and move

**New tables:**
- **jobs**: the unit you start and receive.
  - id, company_id, project_id, team_id, title, goal, acceptance, due_at, priority
  - status, autonomy, plan_mode
  - lead_agent_id, lead_session_id, thread_id
  - budget_usd, spent_usd
  - trigger (owner | schedule | agent), schedule_id
  - created_by, delivered_by, timestamps
- **team_runs**: one agent working one task.
  - id, job_id, task_id, agent_id, session_id, trigger, model, provider_route, state
  - end_reason: done | max_iters | budget | cancelled | halted | error | refusal | empty | clarifying | interrupted. This is the Starnet enum (shared/events.js:49-70) plus halted and interrupted.
  - turns, tokens_in, tokens_out, usd, fallback_used, started_at, ended_at, heartbeat_at
- **run_steps** (append-only): run_id, seq, kind (tool_intent | tool_result | message), tool, args_summary (redacted), args_digest (sha256), ok, ms. Token deltas are never stored.
- **handoffs**: a persisted copy of the kernel `Handoff` (kernel.rs:83-99), plus job_id and task_id.
- **team_threads**: id, team_id, job_id, title, kind (team_room | job).
- **thread_messages**: id, thread_id, seq, author_kind, author_id, body, mentions JSON, card JSON (plan | question | approval | deliverable | handoff | budget).
- **deliverables**: id, job_id, task_id, produced_by, kind, workspace_path, title, summary, sha256, status (submitted | accepted | rejected), reviewed_by, review_note.
- **approvals**: the durable backing for ApprovalManager. Today its pending items live in a DashMap with oneshot senders (approval.rs:18-28). Fields: id, team_id, job_id, task_id, run_id, agent_id, kind (tool | plan | deliverable | spend), tool, args_summary, risk, state (pending | approved | rejected | expired | stale), requested_at, decided_at, decided_by.
- **team_events** (append-only, the truth behind the stream): seq PK, tenant_id, team_id, job_id, name, schema_version, actor_kind, actor_id, subject_id, payload JSON, ts. Indexed on (team_id, seq).
- **op_ledger**: (scope, key = sha256 of tool + canonical args, result). A retry never repeats a successful mutating tool call.
- **system_flags**: holds the persisted E-STOP.

**Schedules:** add `CronAction::TeamJob{team_id, goal_template, acceptance, autonomy}` and `CronAction::TeamStandup{team_id}` to freeco-types/src/scheduler.rs:110-130.

**State machines.** Each transition is one SQLite transaction that updates the row and inserts the `team_events` row. Illegal moves are rejected.
- **Job:** draft -> planning -> awaiting_approval (skipped only when autonomy=auto and plan mode is off) -> running <-> paused -> review -> delivered.
  - Other end states: cancelled, failed.
  - review -> delivered only by a person.
- **Task** (on `status`):
  - pending -> in_progress (claim or dispatch) -> review -> completed
  - in_progress -> failed -> pending (if attempt < max_attempts), otherwise blocked
  - blocked -> pending (a person unblocks it)
  - any -> cancelled
- **Run:** pending -> admitted -> running <-> waiting_approval -> ended(reason).
- **Approval:** pending -> approved | rejected | expired (24 h).
  - On restart, pending -> stale.
  - Deciding a stale approval re-queues the task. It never resumes a dead run.
- **Team:** active <-> paused; active or paused -> halted -> active; any -> archived.

**Relations:**
- Company 1-n Project and Company 1-n Team.
- Project 1-n Job and Team 1-n Job.
- Job 1-n Task, Task 1-n Run, Run 1-1 Session.
- Job 1-n Deliverable.
- Job 1-1 Thread and Team 1-n Thread.
- Approval n-1 Run, Task or Job.

---

## 5. Coordination engine and events

**New module:** `crates/freeco-kernel/src/teams/` with `store.rs`, `events.rs`, `jobs.rs`, `gate.rs`, `registry.rs`, `dispatcher.rs`, `review.rs`, `recovery.rs` and `tools.rs`. The kernel owns the work state. Agents and the UI send commands and read events.

**A. Run control**
- **RunRegistry** `{run_id -> (agent_id, team_id, AbortHandle)}`.
  - FACT: `running_tasks` is keyed by AgentId, and insert overwrites the previous handle (kernel.rs:163, :3613).
  - Team runs use the RunRegistry. `running_tasks` stays for one-to-one chats.
  - `run.ended` is written from a drop guard (the AbortOnDrop pattern, kernel.rs:9885).
- **Gate:** admission control.
  - A global cap of 3 and a per-team cap of 2, counting distinct agents. FACT: there is no Semaphore or `max_concurrent` in kernel.rs today.
  - Budget checks use `MeteringEngine::check_quota` and `check_global_budget` (metering.rs:27-101), plus new job and team caps.
  - **Disk guard:** no new job is admitted when free space on the data volume is below `teams.min_free_gb` (default 10 GB).
    - It also checks host C: when that path is visible to the daemon. Whether the container can see C: is NOT VERIFIED.
    - Until then, the dashboard shows the last measured C: figure, entered by the backup script.
- **E-STOP and Halt:** `Engine::halt(team|system)` works in this order:
  1. write the flag to the DB first;
  2. abort every RunRegistry handle in scope;
  3. call `stop_agent_run` (kernel.rs:4945);
  4. end the runs as `halted`.
  - FACT: `freeze_system` only sets `Suspended` (routes.rs:16640-16668), and agent_loop.rs has no `Suspended` check. So today a freeze does not stop runs in flight, and the flag is lost on restart.
  - Fix: `/api/system/freeze` calls `Engine::halt(System)`.
- **Boot recovery:**
  - Runs left without a live handle become `ended(interrupted)`. Their task goes back to pending with attempt+1, and a system note in the thread names the last step.
  - A tool intent without a result is never replayed.
  - Pending approvals become stale.
  - Expired leases are swept every 30 s.

**B. Start.** `POST /api/teams/{id}/jobs` creates a draft job and moves it to planning.
- It reuses `start_team_run` (kernel.rs:2640-2722), which creates the lead's session, files it with `org.assign_session` and sends the kickoff.
- The fire-and-forget spawn becomes `Engine::start_run`, which writes the run row and registers the handle.
- The kickoff text (kernel.rs:2705-2712) asks for a plan.

**C. Plan.** New lead tools, registered beside `agent_send` and `agent_delegate` (tool_runner.rs:661-662). Each tool checks that the calling agent is on the team.
- `team_ask`:
  - at most 2 questions, each with 2-3 choices and a default;
  - posts a question card and ends the run with `clarifying`;
  - scheduled jobs never ask: they block and notify you instead.
- `team_plan_submit` `[{key, title, description, assignee, depends_on[], acceptance}]`. The server validates it: assignees must be seats, there may be no cycles, and there may be at most 25 tasks.
- A **host gate** refuses write and execute tools while the job is planning.
- If plan mode or autonomy requires it, the job moves to awaiting_approval and an approval of kind `plan` is created.

**D. Dispatch.** One tokio loop, woken by events and by a 10 s tick.
- It selects ready tasks by priority, then due_at, and asks the Gate for admission.
- Each agent task opens a new session filed under the team. The kickoff carries the task, its acceptance, the dependency outputs (quoted as data) and the roster.
- **This fixes a dead path.** FACT: `task_claim` is called only from the agent tool (tool_runner.rs:682), so a card posted by a person wakes no one today. The dispatcher wakes the assignee, once per task_id.
- A person's task becomes a card plus a notification. A person is never auto-run (people.rs:8-12).
- Unassigned tasks go to the seat with the matching function, otherwise to the lead.

**E. Work and talk.**
- Inside a team run, `agent_send` and `agent_delegate` write a `handoffs` row plus a thread message.
- `agent_delegate` also creates a task.
- Workers finish with `task_submit{summary, deliverables[]}`, which moves the task to `review`.

**F. Review.**
- auto: the lead reviews.
- approve_plan: the lead reviews, and deliverables reach you.
- ask_each_step: a person reviews each task.
- A rejection creates a new attempt or a rework task.
- Runs ending `empty`, `error`, `max_iters` or `refusal` fail the task. It retries once, then becomes blocked with a Needs-you card.
- A budget stop pauses the job; it is not a failure.
- Retries pass through `op_ledger`, whose mutating-tool list comes from `ApprovalManager::classify_risk` (approval.rs:161).

**G. Deliver.** When every task is completed, the job moves to review. The lead writes a `team_report` deliverable, and you accept it or send it back.

**H. Control.** `POST /api/jobs/{id}/pause|resume|cancel` act through the RunRegistry. You steer by posting `@agent` in the job thread.

**Events.** A `TeamEvent` enum in `freeco-types/src/team_event.rs` (schema v1, additive only).
- It is published as `EventPayload::Team` (freeco-types/src/event.rs:72-87) on the EventBus (event_bus.rs:40, :101), after the transaction commits. The SQLite log is the truth.
- Event names:
  - job.created, job.status
  - plan.proposed, plan.decided
  - task.created, task.ready, task.assigned, task.submitted, task.accepted, task.rejected, task.blocked
  - run.started, run.tool, run.ended, run.waiting
  - agent.state, provider.fallback
  - handoff.started, handoff.finished
  - thread.message
  - approval.requested, approval.decided
  - deliverable.submitted, deliverable.decided
  - schedule.fired, schedule.skipped
  - budget.threshold (80% and 100%), queue.status
  - team.state, system.halted
- Payloads carry ids and short redacted titles only. Bodies come from GETs that check access.
- An **emitter-coverage contract test** requires every variant to have at least one emitter call site.

---

## 6. Communication

1. **Threads.** Each team has one "Team room" thread, and each job has its own.
   - The backend owns membership, delivery and the transcript.
   - `@agent` delivers into that agent's current task session through `send_message_in_session` and `resolve_conversation`, which refuse cross-agent sessions (kernel.rs:2730-2760).
   - A message with no mention reaches only the lead, and only while the job is running.
   - Agent-to-agent traffic is mirrored into the thread, collapsed by default.
   - Agents use `team_post` and `team_read`.
2. **Cards.** Each button calls a real endpoint.

   | Card | Buttons | Endpoint |
   |---|---|---|
   | plan | Approve / Edit / Send back | `/api/jobs/{id}/plan/decide` |
   | question | the offered choices | `/api/jobs/{id}/answer` |
   | approval | Approve / Reject | existing `/api/approvals/{id}/approve` and `/reject` (server.rs:878-886), with a new server-side check of who may decide |
   | deliverable | Open / Accept / Send back | `/api/deliverables/{id}/decide` |
   | handoff | none (status only) | none |
   | budget | Resume / Raise cap | not named |

3. **Who may decide:** owner, admin or team Lead. Anyone else gets 403. Every decision is written to the audit trail (audit_trail.rs).
4. **Chamber.** Team threads appear in the unified inbox as kind `team` (chamber.rs:258, :418, :500).
5. **Channels.** Off by default.
   - When on, outbound notifications only, each with a signed one-time link to the dashboard.
   - No approval by reply text.
   - How channel_bridge.rs routes inbound messages is NOT VERIFIED.
6. **Needs you.** One list of plan approvals, tool approvals, questions, deliverable reviews, blocked tasks and budget stops. It extends the sidenav approvals list and the `needs-me` filter (sidenav.js:20-31).
7. **Stand-ups.** `CronAction::TeamStandup` posts a card built from `team_events`. The template version uses no LLM.

---

## 7. Screens

**Layout:** Alpine.js in the Claude Code / Manus style: main nav, a second side panel, the work area, and a right-hand agent's computer panel that can be split.
- Only the brand greens are used for accents. Error and needs-you states use the existing tokens, always with words.
- Every screen is checked in light and dark mode and at 400 px width.

| Screen | Real data | Actions (endpoint) |
|---|---|---|
| **Nav** | The existing **Teams** entry (index_body.html:175-177) opens the hub. The Starnet rows are removed. **Projects** (:172-174) opens the Org and Projects screen. | Navigate |
| **Second side panel** (extends sidenav.js:11-31) | **Company switcher** at the top, then a Project > Team > Job tree with status dots, a Needs-you badge, and the needs-me / running / scheduled / done filters | **+** menu: New company / project / team (from template) / job / task / schedule / invite person |
| **Company overview** (new tab in the Org screen) | Per company: teams, active jobs, open Needs-you items, spend today and this month (`team_runs.usd`), deliverables this week | Create project or team. **Move team to another company** (admin, via the team update route with `company_id`; whether the existing PUT accepts `company_id` is NOT VERIFIED, and it is added if not). Archive. |
| **Projects** (projects.js adapted; it already calls `/api/org/projects`, `/companies`, `/overview`, `/teams`, `/teams/{id}/run`, projects.js:65-302) | Project goal, due date, success criteria, teams, its jobs with status, its deliverables, its spend | Edit project (existing PUT `/api/org/projects/{id}`). New job in this project. Open job. Its old direct "Run team" button now creates a job. |
| **Org setup wizard** (wizard.js; templates from bundled_templates.rs) | Companies, templates, existing agents | Create company, project and team; fill seats; invite people; set autonomy, caps and hours |
| **Team Room**, left pane: thread | `thread_messages` and cards | Post, @mention autocomplete, card buttons |
| Tab **Plan** (live to-do) | Job tasks in dependency order with assignee, status, time and cost | Edit while planning; Approve plan or Send back; plan-mode toggle |
| Tab **Board** (teams.js board kept) | `task_queue` in the 4 existing columns, plus blocked and failed badges | Drag sends PUT `/api/org/teams/{id}/tasks/{task_id}` with `version` (409, then refetch) |
| Tab **Floor** (`js/teams-floor.js`) | Seats as desks. Boxes are in_progress or review tasks. Arrows are `handoffs`. A queue tray shows `queue.status`. Desk state comes from `agent.state` and `run.*`. | Desk opens the agent's computer. Box opens the task. Red "!" gives inline Approve and Reject. Accessible list mirror. Reduced motion. |
| Tab **Deliverables** | `deliverables`, with escaped previews | Accept / Send back |
| Tab **Runs** | `team_runs`: agent, task, model and route, turns, $, reason | Cancel run |
| Tab **Schedule** | The team's cron jobs, next run, last result | Run now / Pause / Edit |
| Tab **Budget** | Spend by job, agent and day | Change caps (admin), Resume |
| **Agent's computer** (right panel; reuses the chat side-panel tabs, index_body.html:1818-1820) | New **Live** tab: `run_steps`, `run.tool` events and `/api/agents/{id}/message/stream` | Stop run; open full chat |
| **Split view** | Any tab next to the agent's computer or a thread | Resizable divider, saved in localStorage inside try/catch |
| **Header** | Team state pill | Pause or Halt team (Lead+); global **E-STOP** (admin) with an inline confirm |
| **Needs-you inbox** (extends approvals.js) | All open decisions | Buttons inline |
| **Command palette** (app.js:479-483) | none | New job for team, Message team, Approve next, Open Needs you, Pause job, Agent's computer for, Go to team or company, E-STOP |

**Binding rule:** a view loads `GET /api/teams/{id}/snapshot`, then opens `GET /api/teams/{id}/events/stream` (SSE, resuming from `team_events.seq` via Last-Event-ID). On a gap it reloads the snapshot. No animation runs without an event.

---

## 8. Runtime and the WASM answer

**Short answer: no.** Starnet cannot run in a permanent WASM container inside FreEco, and its agents do not need one.

**FACT about Starnet:**
- It is one Node process serving HTTP and SSE on :8787 (CODE_MAP.md).
- It is about 35k+ lines of coupled globals (mission INVENTORY.md section E).
- It uses fs, http, crypto, child_process and Tauri.
- Its "agents" are prompts plus tool allowlists run by one loop (sidecar/loop.js).
- Your rules also forbid running this untrusted code.

**FACT about FreEco's WASM:**
- Wasmtime 49 in freeco-kernel-runtime/src/sandbox.rs, with fuel and an epoch timeout (sandbox.rs:110-113, :177-190).
- A one-shot `execute(json) -> json` ABI (sandbox.rs:7-23).
- `timeout_secs: Some(30)` (kernel.rs:3650).
- `max_memory_bytes` is "reserved for future enforcement" (sandbox.rs:38), so memory is not capped.
- No WASI and no JS engine.
- The host calls (host_functions.rs:20-45) include **no LLM call**.
- Per the engine design, the module is read and compiled again for every message. It is read from `wasm_path` per call (kernel.rs:~3640). Compiling it again each time was NOT re-verified in this pass.

**INTERPRETATION:**
- Running Starnet would mean compiling a JS engine to WASM and re-creating Node's process, file and network APIs as host calls. That is a port larger than FreEco Teams.
- An LLM agent's work is waiting on OmniRoute HTTP calls, so WASM isolation adds nothing there.
- The risky part is the tools, and those already go through capabilities and the podman sandbox.

**Runtime chosen:**
1. **Native agents.** Team agents are native kernel tasks, a few MB per run. The limit is cost, not RAM.
2. **"Permanent" means a permanent identity:** registry entry, seat, memory, thread history and kv state, all in SQLite. The agent is rehydrated on demand.
3. **No container per agent.** Only 19 GB is free on C:, and RAM is 16 GB.
4. **Optional `wasm` seat kind** for deterministic steps such as validators and formatters, through the existing `execute_wasm_agent`. State lives in kv_get / kv_set, and it costs nothing on OmniRoute.
5. **Later (Phase 8, optional):**
   - a ResourceLimiter that enforces `max_memory_bytes`;
   - a module cache;
   - a timeout set per manifest.
   - **No `llm_complete` host call in v1.** If one is ever added, it needs an explicit capability plus metering.

---

## 9. Security and access

**1. Access matrix.** Enforced by `require_team_access` (team_access.rs:172) in every new handler. Owner and Admin manage all teams (team_access.rs:54).

| Account role -> | Viewer | **Kid** | User (team viewer) | User (team member) | User (team lead) | Admin / Owner |
|---|---|---|---|---|---|---|
| See own teams' rooms, jobs, snapshot, events | yes | **only if seated, read-only** | yes | yes | yes | all teams |
| Be seated on a team | viewer only | **viewer only** (default, decision 16) | yes | yes | yes | yes |
| Post messages, create tasks or jobs, move cards | no | **no** | no | yes | yes | yes |
| Decide approvals, accept deliverables, edit or approve plans, pause, cancel, halt own team, run own team | no | no | no | no | yes | yes |
| Create teams or companies, move teams, autonomy, budgets, schedules, channels | no | no | no | no | no | yes |
| E-STOP set **and release**, freeze and unfreeze | no | no | no | no | no | yes |

- Kid is capped at read-only on teams, matching auth.rs:15 ("no config, spawn, kill").
- A Kid can never be the target of `@mention` delivery from agents outside kid-safe agents. Whether a "kid-safe" marker exists on agents is NOT VERIFIED.

**2. Middleware.**
- FACT: GET needs only a sign-in (middleware.rs:211-215), and `is_team_work` covers only members and tasks (middleware.rs:238-253).
- The new team-work routes are added to `is_team_work`, each with a test next to middleware.rs:851-895:
  - `/api/teams/{id}/jobs`
  - `/api/threads/{tid}/messages`
  - `/api/jobs/{id}/*`
  - `/api/deliverables/{id}/decide`
  - `/api/tasks/{id}/submit|unblock`
  - `[_, "run"]`
- The test at :891 (running a team is admin-only) changes deliberately so Leads can run their own team (decision 15).
- **E-STOP:** `POST` and `DELETE /api/system/estop`, and `POST` and `DELETE /api/system/freeze` (server.rs:866-869), are not team work, so they fall to `Action::ChangeSystem` (middleware.rs:229). Its required role is NOT VERIFIED. The plan adds:
  - a middleware test asserting that both methods on both paths return `Some(UserRole::Admin)` or higher;
  - a `Caller` and an `role >= Admin` check inside both handlers (today `freeze_system` takes no Caller, routes.rs:16640);
  - an audit entry naming who set or released the stop.

**3. Leaks closed in Phase 0 (FACT):**
- `GET /api/comms/events` and `/events/stream` take no Caller (routes.rs:15205-15320). They are filtered by `team_agents_visible_to`, and admin sees all.
- `GET /api/approvals` takes no Caller (routes.rs:13518). It is filtered per team.
- `comms_task` records `"ui-user"` (routes.rs:15428). It records the caller instead.
- `run_team` takes no Caller (org_routes.rs:600-604). It gets a Caller plus a Lead check, and records `started_by`.
- The Starnet team-name leak (live_routes.rs:189-194) is fixed by the per-team snapshot.
- comms.js (comms.js:27-42) and approvals.js are checked against the filtered responses in the same PRs.
- The `/api/teams/floor` hand-offs are already filtered to visible agents (teams_routes.rs:175-187). No change is needed there.

**4. Stream.**
- Access is checked when the stream opens.
- The visible-team set is recomputed when membership changes.
- Events for other teams are dropped.

**5. Agents.**
- Team tools refuse any team the calling agent is not on.
- An agent cannot approve its own requests, change budgets or add members. "Add member" goes through hire review (hire_review.rs, not read).

**6. Prompt injection.**
- People's and channel text reaches agents as user-role content, never as system text.
- Dependency outputs are quoted as data.
- Previews are escaped and CSP-clean.
- The planning gate is enforced by the host.

**7. Secrets and requests.**
- `secret_redact.rs` runs on run_steps and event payloads, and `secret_guard.rs` on messages, before anything is stored.
- CSRF and the rate limiter cover the new routes. Moves use optimistic versions.

**8. Local-first.** No new service and no new listener. Models go only through OmniRoute.

**9. Process.**
- No AI attribution in code, commits or PRs. Your memory rule overrides the harness reminder.
- CI is never bypassed.
- Releases go out only through the `release` label.
- Root or system changes only after you approve them.

---

## 10. Reuse vs build

**KEEP:**
- freeco-memory: org.rs, org/people.rs, substrate.rs:588-800 (board, claim, release), board.rs.
- freeco-api: team_access.rs, middleware.rs (extended), org_routes.rs, teams_routes.rs, chamber.rs, channel_bridge.rs, secret_guard.rs, csrf.rs, rate_limiter.rs.
- freeco-kernel: kernel.rs `start_team_run` (:2640), Handoff (:83-99, :2504-2525), the hand-off sites (:9804, :10198), `team_task_post` (:10348), `stop_agent_run` (:4945), AbortOnDrop (:9885); event_bus.rs, approval.rs, metering.rs, cron.rs, audit_trail.rs.
- freeco-kernel-runtime: activity.rs, secret_redact.rs, sandbox.rs, host_functions.rs.

**Dashboard page fates (explicit):**

| File | Fate |
|---|---|
| `teams.js` | **Becomes the hub.** Its board and floor become the Team Room tabs. The nav entry and route `#teams` are kept. |
| `projects.js` | **Adapted** into the Org and Projects screen: company switcher, company overview, project detail with jobs, deliverables and spend. Team creation and membership calls are kept. "Run team" now creates a job. |
| `live.js` | **Kept** as an admin-only system monitor of all agents. Each card links into the agent's Team Room. Its data source `/api/activity` is unchanged. |
| `comms.js` | **Kept** as an admin view of raw agent-to-agent traffic and topology. After PR-0a a non-admin sees only their teams' traffic. Team conversation itself moves to threads. Folding it away later is decision 17. |
| `chamber.js` | Kept. It gains the team thread kind. |
| `approvals.js` | Extended into Needs you. |
| `sidenav.js`, `wizard.js`, `scheduler.js`, `app.js` | Extended |
| `starnet.js` | Deleted |
| `workflow-builder.js`, `workflows.js` | Untouched in v1 |

**ADAPT:**
- migration.rs: `migrate_v17`.
- substrate.rs: the three new status values, the `agent:`/`user:` assignee reading, the new columns.
- kernel.rs: `start_team_run` creates a job and calls `Engine::start_run`; Handoff writes through to the table.
- approval.rs: backed by a table.
- routes.rs: freeze and unfreeze call `Engine::halt`; caller filters.
- event.rs, scheduler.rs, tool_runner.rs.
- live_routes.rs: `starnet_snapshot` becomes `team_snapshot`.
- org_routes.rs: add project and company summary endpoints, and `company_id` on team update.

**BUILD:**
- `crates/freeco-kernel/src/teams/{store,events,jobs,gate,registry,dispatcher,review,recovery,tools}.rs`
- `crates/freeco-types/src/team_event.rs`
- `crates/freeco-api/src/teams_hub_routes.rs`, with these endpoints:
  - GET/POST `/api/teams/{id}/jobs`; GET `/api/jobs/{id}`; POST `/api/jobs/{id}/plan/decide|answer|pause|resume|cancel|deliver`
  - GET/POST `/api/teams/{id}/threads`; GET/POST `/api/threads/{tid}/messages`
  - GET `/api/teams/{id}/snapshot`; GET `/api/teams/{id}/events/stream`
  - GET `/api/teams/{id}/runs`; GET `/api/runs/{rid}/steps`; POST `/api/runs/{rid}/cancel`
  - GET `/api/jobs/{id}/deliverables`; POST `/api/deliverables/{id}/decide`
  - POST `/api/tasks/{id}/unblock`; GET `/api/needs-you`
  - POST `/api/teams/{id}/halt|resume`; POST/DELETE `/api/system/estop`
  - GET `/api/org/projects/{id}/summary` (jobs, deliverables, spend); GET `/api/org/companies/{id}/summary`
- Dashboard: `js/teams-floor.js`, `js/teams-computer.js`, `js/pages/needs-you.js`, CSS in components.css.
- Docs: `docs/teams.md` and an ADR.

**DELETE:** see section 2. **NOT TAKEN:** any Starnet code.

---

## 11. Delivery phases, merge sequence and release

**Merge and build sequence** (reconciles "one total build", CI per PR and the release label):
1. After you approve this plan, create one integration branch, `feature/freeco-teams`, from main.
2. Every PR below targets `feature/freeco-teams`, not main. CI runs on each PR and must be green; it is never bypassed. The PRs merge into the integration branch in phase order, with **no `release` label**. Nothing reaches main.
   - INTERPRETATION: CI compiling each PR is not the "one total build". That rule means the single build and deploy on your laptop and daemon. Please confirm (decision 12).
3. When all PRs are merged into the integration branch:
   - **Backup.** Prune old backups first. Then back up the memory DB with a dry-run restore, and record the DB size and C: free space. Keep at most 2 backups. Nothing goes to OneDrive.
   - Then run **one total build** of the integration branch: build, full workspace tests `--release` with the GNU toolchain, and `clippy --all-targets -D warnings`.
4. Deploy to the `freeco-daemon` container and run the live acceptance tests below in phase order.
   - A temporary **global test cap of $2/day** is set first through the new budget feature, and live tests use the cheapest OmniRoute route.
   - Every engine PR (3c, 3d, 5a, 6a) also has integration tests with a **mock provider**, so CI spends no tokens.
5. Anything red is fixed by new PRs into the integration branch (CI green), followed by a rebuild of only what changed. The fixing PR says what failed.
6. Finally, open **one PR** from `feature/freeco-teams` to `main`. It lists every change from the diff. Add the **`release` label** to that PR only. No manual version bumps or tags.

| Phase | PRs | Live acceptance (after the build) | Size |
|---|---|---|---|
| **0 Security and visible replacement** | **PR-0a** filter comms events and stream by caller; comms_task records the caller; comms.js checked. **PR-0b** filter `GET /api/approvals` per team; server-side decide check (owner, admin, Lead); approvals.js checked. **PR-0c** remove the Starnet page, nav rows, palette and validPages entries, route, docs and test; per-team `GET /api/teams/{id}/snapshot`; overview drops teams without access; sprites removed per decision 6. **PR-0d** E-STOP and freeze role pinning: middleware test plus Caller and Admin check in `freeze_system` and `unfreeze_system`, with audit. | A User on one team sees only that team's comms and approvals; admin sees all. No "Starnet" text and exactly one "Teams" nav entry. `/api/starnet/state` returns 404. A User gets 403 on POST and on DELETE `/api/system/freeze`. | M |
| **1 Contract and durable core** | **PR-1a** docs/teams.md (entities, state machines, status mapping, events, access matrix) plus ADR. **PR-1b** `migrate_v17` (task_queue new columns only, status values, jobs, team_runs, run_steps, handoffs, threads, messages, deliverables, approvals, team_events, op_ledger, system_flags, team, project and company columns) plus tests on a fixture DB with old bare-id `assigned_to` rows. **PR-1c** TeamStore transitions (the single writer of `status`), TeamEvent, EventPayload::Team, retention prune; legal and illegal move tests. **PR-1d** Handoff write-through. | Existing boards show the same cards in the same columns. A card claimed by an agent still moves to doing. After a restart, the last hand-offs are still shown. | L |
| **2 Run control and safety** | **PR-2a** RunRegistry plus Gate (3 global, 2 per team, budget, disk guard 10 GB). **PR-2b** persisted E-STOP and team halt; freeze rewired to abort. **PR-2c** approvals table, stale on restart. **PR-2d** boot recovery, lease sweep, op_ledger. | E-STOP during a job: all desks idle within 2 s, runs end `halted`, and the stop survives a restart. Only admin can release it. A restart mid-run sends the task back to pending with a note and nothing runs twice. | L |
| **3 Coordination engine** | **PR-3a** job lifecycle plus `POST /api/teams/{id}/jobs`. **PR-3b** `team_ask`, `team_plan_submit` plus the planning gate. **PR-3c** dispatcher with wake-on-post and person cards. **PR-3d** `task_submit`, review, retry, rework, `team_report`, person-only delivery. **PR-3e** job and team budgets, thresholds, pause and resume. **PR-3f** HTTP integration test with a mock provider: a 3-task DAG runs to delivered. | Job "one-page product brief" for 3 agents: the plan has 3 tasks; you approve; tasks run in order with at most 2 at once; review; you accept; delivered. A $0.05 job cap pauses the job. A card posted by hand wakes its agent. | XL |
| **4 Team event stream** | **PR-4a** emitters plus the emitter-coverage test. **PR-4b** SSE with Last-Event-ID resume, keep-alive and access filter; snapshot reconcile. | Admin and a scoped user see only their own teams' events. A reconnect replays without gaps. | M |
| **5 Communication** | **PR-5a** threads, @mention delivery, mirroring, `team_post` and `team_read` (mock-provider test). **PR-5b** cards, decide endpoints, audit. **PR-5c** `/api/needs-you`, Chamber team kind, outbound channel notices with signed links (off by default). | `@writer make it shorter` gets a reply in the thread. A Member gets 403 approving; a Lead succeeds. A Kid seated as viewer can read but gets 403 posting. | L |
| **6 Schedules** | **PR-6a** `TeamJob` and `TeamStandup`, scheduler form, unattended jobs block instead of asking, fired and skipped events (mock-provider test). | Stand-up "Run now" posts a card built from that day's events. With the team halted, `schedule.skipped(halted)`. | M |
| **7 Dashboard** | **PR-7a** teams.js becomes the hub: Team Room tabs, split view, plan mode, header halt and E-STOP. **PR-7b** teams-floor.js, events only, accessible list, reduced motion. **PR-7c** sidenav company switcher and tree, + menu, badge, palette, wizard. **PR-7d** projects.js becomes the Org and Projects screen with company overview, project summary and move-team; summary endpoints. **PR-7e** agent's computer Live tab; live.js links into the Team Room. | From an empty org: wizard, then company, project and team (3 agents, 1 person); + New job in that project; approve the plan; boxes move; click a desk for terminal and browser in split view; approve from the red "!"; accept the deliverable. The project and company pages show the job, the deliverable and the spend. Move the team to a second company. Light and dark, 400 px. | XL |
| **8 WASM seats (optional)** | **PR-8a** `wasm` seat through `execute_wasm_agent`. **PR-8b** ResourceLimiter, module cache, timeout per manifest. | A validator seat rejects a draft under 200 words. A module that loops forever is stopped and the task fails cleanly. | M |
| **9 Docs and release** | **PR-9a** docs/teams.md final, api-reference, feature register, ROADMAP, CHANGELOG, GitHub project, temp files cleaned. **PR-9b** the integration-branch-to-main PR with the `release` label (step 6). | CI green. Phases 0-8 acceptance recorded in ROADMAP. Marked "watched live" only after that. Test cap removed. | M |

---

## 12. Risks

1. **The 16 GB laptop.** Mitigation: the Gate (3 global, 2 per team), queued dispatch, no container per agent.
2. **Disk.** C: has **19 GB free (93% used, measured)**. The WSL virtual disk grows into C:, while the container reports 895 GB free.
   - The guard refuses new jobs below 10 GB free.
   - Prune backups before the build and keep at most 2.
   - Retention defaults to 30 days or 200k events. It is re-set after measuring bytes per event post-build.
   - Deliverables stay in the container workspace.
   - Whether the daemon can read host C: free space is NOT VERIFIED.
3. **Cost runaway.** Mitigation: caps per job, team and day; at most 2 attempts; fallback cost recorded; the $2 test cap during acceptance.
4. **Dead wiring.** Mitigation: the emitter-coverage test, HTTP integration tests, and a live test per phase.
5. **One build validates about 30 PRs late.** Mitigation:
   - additive migrations;
   - CI green per PR;
   - the integration branch keeps main clean until everything passes;
   - decision 12 allows an earlier build.
6. **Status-value change.** Adding `blocked`, `failed` and `cancelled` could confuse existing readers. Every reader of `task_queue.status` (substrate.rs:672, :702, :751, :783, :843, :1021, board routes) is checked in PR-1b. The new values never match `'pending'`, so the claim stays safe.
7. **LLM plan quality.** Mitigation: server-side validation, approve_plan by default, Send back.
8. **Agents bypass the board.** Mitigation: delegate creates a task, and all traffic is mirrored.
9. **Breaking comms.js and approvals.js.** Mitigation: they are checked in PR-0a and PR-0b.
10. **Prompt injection.** Mitigation: user-role content, quoted data, the planning gate, approvals.
11. **SQLite contention** on one mutex (substrate.rs:649-660). WAL is on. Mitigation: no token rows; batched run_steps.
12. **SSE per-origin limit.** Mitigation: one team stream per open Team Room.
13. **NOT VERIFIED:**
    - channel_bridge inbound routing;
    - `/api/org/teams/{id}/run` and agent_delegate end to end on a live daemon;
    - the role required by `Action::ChangeSystem`;
    - whether the team update route accepts `company_id`;
    - a kid-safe agent marker;
    - Starnet module internals beyond their headers;
    - whether the deprecated `tasks` table has rows on the live DB (check read-only during the backup step).

---

## 13. Owner decisions (recommended default first)

1. **Task store.** Extend `task_queue` and keep `status` and `assigned_to` as the single source. Leave `tasks` deprecated and untouched.
2. **Autonomy.** approve_plan, with plan mode on.
3. **Concurrency.** 2 per team and 3 in total, adjustable up to 6.
4. **Who approves.** Owner, admins and team Leads.
5. **Agent-to-agent messages.** Mirrored in full, collapsed by default.
6. **Sprites.** Delete them and draw plain green desks.
7. **Spend caps.** $5 per job, $10 per team per day, $20 per day globally. Auto-pause with one-click Resume.
8. **Channels.** Off. When on: outbound notices with signed dashboard links; approve only in the dashboard.
9. **WASM.** An optional `wasm` seat. No long-lived actors and no `llm_complete` in v1.
10. **Unit name.** "Job".
11. **Old pages.** teams.js becomes the hub. live.js stays as the admin monitor.
12. **Build rule.** Integration branch, CI green per PR, one total build on the laptop, one release-labelled PR to main. Alternative: an early build after Phase 0.
13. **Halt and E-STOP.** Leads halt their own team. Only owner and admin set or release the E-STOP.
14. **Retention.** 30 days or 200k events, revisited after measurement.
15. **Leads run their own team.** Yes, recorded as `started_by`.
16. **Kid accounts.** Seatable only as team viewer (read-only); never post or decide.
17. **comms.js.** Keep it as an admin traffic view in v1. Decide on folding it into threads after the live test.
18. **Disk guard.** 10 GB minimum free. Optionally mount a read-only view of host C: into the daemon so the guard can see the real free space.
19. **Live-test budget.** A $2/day global cap during acceptance, using the cheapest route.
