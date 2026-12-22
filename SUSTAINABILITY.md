# Sustainability Commitment

FreEco.ai is an Agent Operating System developed by the Free Eco Association,
a non-profit association based in Geneva. This document states what the
project commits to and what it asks of the people who use and redistribute it.

**This is not a licence and adds no licence restriction.** FreEco.ai is
licensed under MIT OR Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`). Nothing
here limits the rights those licences grant, and both remain standard
open-source licences. The commitments below bind the project's own work; the
requests are requests.

## 1. Energy-aware defaults

- Local-first inference where the hardware allows it: run models on the
  machine when a capable GPU is present, and fall back to a remote provider
  when it is not, rather than running slow local inference that burns energy
  for poor results.
- Efficient models first: route routine tasks to the smallest model that does
  the job, and use large models only when a task needs them.
- No needless polling: prefer events, push and back-off over tight loops;
  background schedules run only when there is work.
- Batch work where it is safe to: group requests, embeddings and sync jobs
  instead of sending them one at a time.

## 2. Data minimisation and privacy

- Data is stored locally by default, under the user's own control.
- No telemetry by default. Anything that sends usage data off the machine must
  be opt-in, documented, and switchable off.
- Collect only what a feature needs, and keep it only as long as needed.

## 3. Longevity and repairability

- Run on older and modest hardware, not only on the newest machines.
- Use open, documented formats (TOML, JSON, Markdown, SQLite) for
  configuration and data.
- Export everything: users can take their agents, memory, settings and data
  out of FreEco.ai in open formats and move them elsewhere.
- Prefer fixing and maintaining over replacing; avoid forced upgrades that
  drop support for working setups.

## 4. Responsible use (requests, not licence terms)

The project asks users and redistributors not to use FreEco.ai:

- for mass surveillance of people;
- in weapons or weapons systems;
- to accelerate the extraction of fossil fuels.

These are requests made in good faith. They are **not** conditions of the MIT
or Apache-2.0 licences and do not restrict any right those licences grant.

## 5. Supply-chain transparency

- Third-party software is mirrored into the FreecoDAO organisation and audited
  there before the project adopts it; forks are compared and the audit is
  recorded before anything is wired in.
- Vendored files are pinned and checksummed (see
  `crates/freeco-api/static/vendor/VERSIONS.md` and `SHA256SUMS`).
- Third-party origins and notices are listed in `THIRD_PARTY_NOTICES.md`.

## 6. Reporting a sustainability concern

If you see FreEco.ai falling short of these commitments (wasted energy,
unexpected data leaving the machine, a dependency that was not audited, a
format that locks data in), open an issue at
https://github.com/FreecoDAO/freeco-ai-os/issues and describe what you
observed. More about the project: https://freeco.ai.
