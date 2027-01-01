# CLAUDE.md — apps/documentation

Docusaurus site that ships to **`docs.tealstreet.io`**. Two content roots:

- `docs/**` → main docs at `/docs/*` (V3 + V2 docs, one plugin instance)
- `cli/**` → CLI docs at `/cli/*` (separate `@docusaurus/plugin-content-docs` instance, sidebar in `sidebarsCli.js`)

`**/CLAUDE.md`, `**/TODO.md`, `**/*.private.md` are excluded from the built site via `docusaurus.config.js` `docs.exclude`. Author convention notes inline without leaking.

## RULE — landing a doc on master is NOT publishing it

Merging to `master` only builds a **Preview** deployment on Vercel. Production is a separate, manual step.

### Vercel project

- Project: **`tealstreet-docs-monorepo`** (under team `tealstreet-b565b19f`)
- Root directory: `apps/documentation`
- Production branch: **`prod-docs`** — an intentionally parked branch. It does not move; the Vercel project tracks it so master pushes can't auto-deploy prod.
- Build rule: **`ignoreCommand` in `vercel.json`**, which runs `scripts/vercel-ignore.sh` in `apps/documentation` (previews build only on `master` and only when `apps/documentation/**` changed; production is blocked by default). It overrides the project's **Ignored Build Step** setting. Never rely on that setting or put the rule there: it was replaced unnoticed in December 2026 with a check of the wrong folder, so no merged docs change built, and the production block was gone (TEAL-1209).
- Branches with a slash: `"*/**": false` under `git.deploymentEnabled` in `vercel.json` turns them off, so feature and mirror sync pushes never queue a docs build. The build rule above skipped them anyway, but only after taking a build slot. Every other branch keeps the default (enabled) and is decided by that rule.

The ignore step fetches only a missing previous deployment snapshot with
`--depth=1 --filter=blob:none`, then compares the two trees with `--no-renames`.
It does not deepen history or require ancestry. An unavailable endpoint or
failed comparison builds conservatively; branch and override gates run first.

### Release flow (the only correct one)

1. Merge docs changes into `master`.
2. Wait for the Vercel Preview build to complete (it appears in the GitHub PR / commit status).
3. Validate the preview URL (smoke-test the homepage + the page you changed).
4. Promote the preview to production. Two equivalent paths:

   **CLI** (one command):

   ```bash
   /opt/homebrew/bin/vercel promote <preview-url> --scope tealstreet-b565b19f
   ```

   **The CLI path needs the override env.** `vercel promote` REBUILDS the source
   deployment as a production deployment, so the Ignored Build Step runs with
   `VERCEL_ENV=production` and cancels it unless `VERCEL_DOCS_ALLOW_PROD=1` is
   set on the project's Production environment
   (`vercel env add VERCEL_DOCS_ALLOW_PROD production --project tealstreet-docs-monorepo --scope tealstreet-b565b19f`,
   value `1`). Remove it again after the promote so the guard is back. Until
   2026-10-11 the script skipped an ALLOWED production build too (it fell
   through to the catch-all), so three promotes in a row were "Canceled" with
   the env set; that is fixed in `scripts/vercel-ignore.sh`. The promote also
   clones the SOURCE deployment's commit, so a script fix only takes effect on
   a preview built after it landed.

   **Dashboard**: Vercel → `tealstreet-docs-monorepo` → Deployments → pick the validated Preview → "Promote to Production". Leave "Use project's Ignore Build Step" **unchecked** when promoting.

5. Confirm `docs.tealstreet.io` serves the new content (hard-refresh; CDN cache flips fast).

### Why this design (don't "fix" it)

- **`prod-docs` is intentionally far behind master** (currently thousands of commits). Promotions in Vercel pin a specific Preview deployment ID to production — they don't move the `prod-docs` ref. Do not fast-forward `prod-docs` to "catch it up"; that's not how the project promotes.
- The ignore script blocks production builds by default so a forced `vercel --prod` deploy can't accidentally publish without a validated Preview. Override env vars exist (`VERCEL_DOCS_FORCE_BUILD=1`, `VERCEL_DOCS_ALLOW_PROD=1`, `VERCEL_DOCS_FREEZE=1`) but should not be needed in normal flow.
- Root-level `docs/**` (NOT `apps/documentation/docs/**`) is internal design/agent material and is intentionally excluded from the Docusaurus build. If a document should become user-facing help, **move it under `apps/documentation/docs/**`in the same commit** so the audience and the build scope stay aligned. Do not add`prebuild`/`prestart`hooks that copy from outside`apps/documentation` — that defeats the root-scoped ignore filter.

### Rollback

Vercel dashboard → Deployments → previous known-good production deployment → "Promote to Production". Same flow, older artifact.

### Function runtime settings (dashboard-only)

Not in `vercel.json`. Set in Vercel **Project Settings → Functions**:

- Fluid compute: disabled
- Function CPU/memory: Basic (`1 GB / 0.6 vCPU`)

### Troubleshooting

- **No Preview build appeared**: check that `vercel.json` still has the `ignoreCommand` above. Changed files must be under `apps/documentation/**` (the ignore script skips otherwise). Check the build log for `VERCEL_ENV` and ignore script output.
- **Preview build skipped unexpectedly**: confirm `VERCEL_DOCS_FREEZE` is not set on the project.
- **A push to master triggered a production deploy**: production branch is wrong. It must be `prod-docs` (parked), not `master`.

## Authoring conventions

- **Whitelist IPs are a docs-local snapshot.** Connect guides render
  `src/components/ProxyFleetIps.tsx`, using `src/components/proxyFleetIpData.ts`.
  Keep this self-contained: the Vercel project root is `apps/documentation`, so
  imports from `packages/proxy-ips-lists` break Preview builds. The snapshot
  mirrors the current Vultr fleet and Bitunix's live passthrough extras from the
  product package; update it deliberately only when those IPs actually change.
  The retired AWS addresses must not reappear in the docs or account setup copy.
  Do not use screenshots as data. Web's `newEgressIps.test.ts` pins the fleet
  against infra.

- **CLI section ships from `apps/cli/CLAUDE.md`'s doc-sync table.** When CLI behavior changes, the matching `apps/documentation/cli/**` doc updates in the same commit. The table lives in `apps/cli/CLAUDE.md` — that's the source of truth for which doc pairs with which code surface, do not duplicate it here.
- **TradingView webhooks are unavailable.** Keep the V3 and CLI status pages at their existing URLs so old links explain what happened. The CLI Operations sidebar is for local hooks and the loopback listener. Arkham setup remains in the V3 Webhooks guide.
- **`docs/trade/enforced-risk.mdx` is linked from the app** ("Learn more" in the risk settings, web and mobile) and holds
  the only explanation of those settings. Keep its URL, update it with any change to enforced risk behaviour, and promote
  it before the web release that relies on it.
- **Mobile app pages quote the app's own labels and error text.** `docs/trade/mobile/**` is written against
  tealstreet-mobile's English strings (`src/mobile/locales/en/trade.json`, plus synced web keys). Re-check those
  strings before editing a step or a troubleshooting heading: the troubleshooting anchors are the error text itself.
  Outstanding screenshots are listed in `docs/trade/mobile/TODO.md` (excluded from the build), and every shot must
  avoid real API keys, secrets and revealed account QR codes.
- **Don't author from root `docs/**`\*\* — that tree is for internal design/agent notes only.
- **Don't create barrel-style index pages** that aggregate content from siblings via build hooks (see above re: ignore filter).
- Keep MD/MDX edits localized — the lint step does not run prettier on MD/MDX to avoid known formatting churn (per `lint:format` scope in `package.json`).

## Commands

See [`README.mdx`](./README.mdx) — `yarn start`, `yarn build`, `yarn lint`, locale variants, and repo-root shortcuts (`yarn docs:dev` etc.) live there. Don't duplicate them here.

## Traps

- Configure SVGs only through `preset-classic`'s `svgr` option. Don't add a second `@docusaurus/plugin-svgr`.
- In the old V2 docs (`version-2.0.0`), link to `/docs/2.0.0/...`, not to pages that exist only in the current version.
