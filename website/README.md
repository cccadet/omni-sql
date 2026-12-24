# omni-sql landing page

Dependency-free static landing page published by `.github/workflows/pages.yml`.
The repository must have **Settings → Pages → Source → GitHub Actions** enabled once.

Live site: https://cccadet.github.io/omni-sql/

Keep feature descriptions aligned with the root README (and its `pt-BR` and
`zh-CN` versions) and `docs/`. Download links open `releases/latest`, the newest
stable version.
Changes under `website/` pushed to `main` automatically deploy through the Pages
workflow; verify the workflow and live page after publishing.

The same workflow builds the documentation site from `apps/docs` and serves it
at `/omni-sql/docs/` (see [Development](../docs/DEVELOPMENT.md#documentation-site)).
Links from this page to the docs use those site paths; the Portuguese page links
to `/omni-sql/docs/pt/`.

The page leads with a capture of the app. The local-analysis section shows the
example in `docs/demo/`; keep its steps and its final sentence aligned with that
demo.

Images are served from `website/assets/` so each Pages deployment contains its
own. The ones in `assets/app/` are copies: change the sources in
`docs/images/app/` and run `bash scripts/build-visuals.sh`, which rebuilds the GIF
and the social card (`og:image`) and updates the copies. The logo, also
the favicon, is a copy of the app's icon (`apps/omni-sql/assets/omni-sql.svg`), as
is `omni-sql.svg` in the repository root. `node scripts/visuals/database-icons.mjs`
exports the database icons of the root README from the app.

Preview with a static server rooted at `website/` (for example,
`python -m http.server 8080 --directory website`). Before publishing, check mobile
and desktop layout, image loading, keyboard navigation, the expandable import
details, and download/documentation links. There is no JS bundle or build step.

## Languages

English is served at `/`; Brazilian Portuguese is served at `/pt/`. Both pages
share styles and assets and remain readable with JavaScript disabled. Keep their
content, section IDs, links, and alternate-language metadata aligned.

`language.js` uses the browser's first supported language on the initial English
entry page, falling back to English. The header's English / Português links use
`?lang=` to select and save a manual preference in localStorage. That choice wins
on later visits to `/`. Direct `/pt/` links remain Portuguese. When storage is
blocked, explicit language links and browser detection still work, but choices
cannot persist. Captures and linked guides stay in English.

Run the language-routing checks with `node --test scripts/website-language.test.mjs`.

## Feature sections

Both pages group the features at `#features`, with a four-link index, and separate
blocks for SQL editing, results, local analysis, MongoDB, S3 and MCP. Keep the
section IDs equal in both languages so the automatic language redirect preserves
deep links. With reduced motion, the GIF is replaced by its final capture.
