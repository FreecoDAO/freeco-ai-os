# Third-Party Notices

FreEco.ai is licensed under the FreEco Ethical Licence 1.0 (see `LICENSE.md`),
a modified Hippocratic License 3.0. Releases up to and including 1.0.2 were
published under MIT OR Apache-2.0 (see `LICENSE-MIT` and `LICENSE-APACHE`),
and those files continue to govern the OpenFang-derived and other third-party
portions. FreEco.ai contains, or is derived from, the third-party works
listed below. Their copyright and permission notices are reproduced or
referenced here as their licences require, and form part of FreEco.ai's
licence terms for those portions.

Rust and npm dependencies pulled in at build time through `Cargo.lock` and
`package.json` are not listed here; their licences travel with the packages.

## 1. OpenFang (upstream project)

FreEco.ai is derived from OpenFang. OpenFang was published under the MIT
License or the Apache License 2.0, at your option. The original copyright
notice and MIT permission notice are reproduced in full:

```
MIT License

Copyright (c) 2024 OpenFang Contributors

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

Apache-2.0 alternative: the OpenFang-derived portions are also available under
the Apache License, Version 2.0, as OpenFang published it, with the notice
"Copyright 2024 OpenFang Contributors". The full Apache 2.0 text is in
`LICENSE-APACHE`.

## 2. Vendored dashboard libraries

Shipped inside the FreEco.ai binary from `crates/freeco-api/static/vendor/`.
Versions and checksums are recorded in `VERSIONS.md` and `SHA256SUMS` in that
directory. Copyright lines below are quoted from the file headers where the
file carries one.

| File(s) | Library | Version | Licence | Copyright notice in the file |
|---|---|---|---|---|
| `alpine.min.js` | [Alpine.js](https://github.com/alpinejs/alpine) | 3.15.8 | MIT | none in the minified file; see upstream LICENSE |
| `chart.umd.min.js` | [Chart.js](https://www.chartjs.org) | 4.4.7 | MIT | "(c) 2024 Chart.js Contributors" |
| `highlight.min.js` | [highlight.js](https://github.com/highlightjs/highlight.js) | 11.11.1 | BSD-3-Clause | "(c) 2006-2024 Josh Goebel and other contributors" |
| `github-dark.min.css` | highlight.js theme "GitHub Dark" | ships with highlight.js | BSD-3-Clause (highlight.js) | author github.com, maintainer Hirse |
| `marked.min.js` | [marked](https://github.com/markedjs/marked) | 15.0.12 | MIT | "Copyright (c) 2011-2025, Christopher Jeffrey" |
| `dompurify.min.js` | [DOMPurify](https://github.com/cure53/DOMPurify) | 3.2.7 | Apache-2.0 or MPL-2.0 | "(c) Cure53 and other contributors" |
| `katex.min.js`, `auto-render.min.js`, `katex.min.css`, `fonts/KaTeX_*.woff2` | [KaTeX](https://github.com/KaTeX/KaTeX) | 0.16.21 | MIT | none in the minified files; see upstream LICENSE |

## 3. Fonts

Self-hosted from `crates/freeco-api/static/fonts/`, as stated in `fonts.css`:

- Inter (`inter-*.woff2`): SIL Open Font License 1.1.
- Geist Mono (`geist-mono-*.woff2`): SIL Open Font License 1.1.

The KaTeX fonts are covered by the KaTeX entry above.

## 4. StarNet sprites

The PNG sprites in `crates/freeco-api/static/starnet/` come from StarNet
(https://github.com/FreecoDAO/starnet, a fork of androoAGI/starnet), MIT
License, "Copyright (c) 2026 Andrew Sims". The full notice and provenance are
in `crates/freeco-api/static/starnet/THIRD_PARTY_NOTICES.md`.

## 5. Development skills in `.claude/skills/`

These are developer tooling in the repository, not part of the FreEco.ai
binary. Each directory keeps its own `LICENSE` file:

- `defuddle`, `json-canvas`, `knap`, `obsidian-bases`, `obsidian-cli`,
  `obsidian-headless`, `obsidian-markdown`: MIT, "Copyright (c) 2026 Steph Ango (@kepano)".
- `founder-board`, `founder-brand`, `founder-cfo`, `founder-competitors`,
  `founder-consumer`, `founder-launch`, `founder-marketing`, `founder-offer`,
  `founder-ops`, `founder-plan`, `founder-pricing`: MIT,
  "Copyright (c) 2026 Jake Schincariol".

## 6. Hippocratic License 3.0 (licence text)

`LICENSE.md` (the FreEco Ethical Licence 1.0) is adapted from the Hippocratic
License 3.0 with the CL, ECO, EXTR, FFD, MIL and SV modules, by the
Organization for Ethical Source, <https://firstdonoharm.dev/version/3/0/cl-eco-extr-ffd-mil-sv.md>.
The Hippocratic License text is licensed under the Creative Commons Attribution
4.0 International licence (<https://creativecommons.org/licenses/by/4.0/>).
Changes: new title, version and copyright line; an added condition 3.1.17
(Animal Protection); the former 3.1.17 renumbered 3.1.18. The Organization for
Ethical Source has not reviewed or endorsed the adapted text.

## Reporting an omission

If you find third-party material in this repository that is missing here,
open an issue at https://github.com/FreecoDAO/freeco-ai-os/issues.
