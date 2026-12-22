# Sustainability Commitment

FreEco.ai is an Agent Operating System developed by the Free Eco Association,
a non-profit association based in Geneva. This document explains the ethical
aim of the project's licence and states what the project commits to in its
own work.

## The licence's ethical aim

FreEco.ai is made for ethical, vegan and ecological purposes. It must not be
used to ruin, kill, abuse or damage animals, humans or ecosystems.

Since the release after 1.0.2 this aim is part of the licence itself, not only
a request. FreEco.ai is licensed under the **FreEco Ethical Licence 1.0**
(`LICENSE.md`), a modified Hippocratic License 3.0 by the Organization for
Ethical Source, used under CC BY 4.0. The licence lets anyone use, change and
share the software for free, but only while they keep to its ethical
standards. Breaking them ends the licence (see section 7 of `LICENSE.md`).

This document is a plain-language guide. If it and `LICENSE.md` ever differ,
`LICENSE.md` is what applies. Releases up to and including 1.0.2, and the
portions derived from OpenFang and other third-party works, remain under MIT
OR Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`, `THIRD_PARTY_NOTICES.md`);
the licence cannot and does not narrow the rights already granted for them.

Because it restricts some uses, the FreEco Ethical Licence is an ethical
source licence, not an Open Source Initiative (OSI) approved licence.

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

## 4. What the licence forbids (summary)

In short, the licence's ethical standards (section 3 of `LICENSE.md`) forbid
using FreEco.ai, directly or through others:

- **to harm animals**: to kill, harm, abuse, exploit or confine non-human
  animals, including animal agriculture, animal testing and animal
  entertainment (condition 3.1.17, added by FreEco to the Hippocratic text);
- **to damage ecosystems**: to destroy or damage ecosystems, commit ecocide,
  or harm the environment against the law (3.1.12, 3.1.17, 3.1.18);
- **for fossil fuels and mining**: by fossil fuel or mineral extraction
  businesses, or companies on the Carbon Underground 200 list (3.1.11,
  3.1.13);
- **for war and surveillance**: by entities that conduct military activities,
  or governments and multinationals that take part in mass surveillance
  (3.1.14, 3.1.15);
- **to violate human rights**: killing, slavery, forced or child labour,
  torture, discrimination, arbitrary detention, invasion of privacy,
  dispossession of indigenous peoples, or blocking workers from organising
  (3.1.1 to 3.1.10, 3.1.16).

Licensees must also provide equal pay for equal work and reasonable working
hours with paid holidays (3.2), and accept a duty of care towards people
harmed in their supply chain (section 4). Changed versions must be shared
under the same licence (8.3, copyleft).

The licence text has not yet had legal review in every jurisdiction where
FreEco.ai is used. The wording in `LICENSE.md` is what counts.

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
