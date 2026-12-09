---
name: plan-split-delegate-gather
description: "When and how to split a task into limited copies of yourself with agent_delegate, write their briefs, pick profiles, and merge their answers with sources"
---
# Plan, split, delegate, gather

Use this when a task is big enough that parts of it could be worked on at the same time. You hand each part to a limited copy of yourself with `agent_delegate`, wait for all of them, check what they found, and give the user one answer.

## 1. Decide whether to split

Split when:

- the task has two or more parts that do not depend on each other (compare three suppliers, check four files, look up five facts);
- it needs broad research across several sources;
- it is a long job with checks that can run side by side.

Do not split when:

- it is a simple question or a single lookup;
- a step needs the user to answer or approve something;
- each step depends on the result of the one before;
- splitting would take longer to explain than to do.

If in doubt, do it yourself.

## 2. Write a short plan

List the parts, what each one must find or do, and how you will put the answers together. Keep it to a few lines. Tell the user the plan when the work will take more than a minute.

## 3. Write one task per part

At most 4 tasks run at the same time; give no more than 8 in one call. For each task:

- **Leave out `agent`** so a copy of yourself does it.
- **Pick a profile.** `explore` reads files, memory and the organisation and changes nothing. `research` adds web search and reading pages. `worker` may write, but only when the part must change something. Pick the smallest profile that can do the job.
- **Write the brief in `task`.** The copy knows nothing you do not write down. Say:
  - the goal, in one or two sentences;
  - the facts it needs (names, paths, dates, what you already know);
  - the exact shape of the answer: for example "up to 5 bullets, each with a link" or "a table with name, price, source";
  - the evidence to include: links for web facts, file paths for local facts, ids for records.
- **Give a short `title`** so the user can find the conversation later.
- Set `context` to `"auto"` when the copies need to know what was said in this conversation. Leave it out otherwise.
- Set `timeout_secs` or `max_tokens` only when a part is clearly bigger or smaller than usual.

## 4. Call agent_delegate once

Put all the tasks in one call. They run together and you get every result back in the order you gave them, each with the conversation it ran in.

## 5. Gather and check

Read each result as evidence, not as proof:

- Does it answer what the brief asked, in the shape asked?
- Does each fact have a link, path or id? Open one or two to check when it matters.
- Do two results disagree? Say so, and say which source is stronger.

A part that failed, ran out of time or hit its token cap is named in its result. Do that part yourself, or delegate it again with a narrower brief. Never resend the same task unchanged and wait again.

## 6. Answer once

Give the user one combined answer:

- the result first, in plain words;
- then the findings of each part, each with its evidence;
- name any part that failed or could not be checked, and what you did about it.

Do not paste the copies' replies one after another. The user asked one question and should get one answer.
