# Reformed Agent documentation

Use Node.js 26 to match the [Docs workflow](../.github/workflows/docs.yml).
From `website/`, install the locked dependencies and start the local site.

```sh
npm ci --ignore-scripts --no-audit --no-fund
npm start
```

Run `npm run typecheck` to check the site configuration, then `npm run build`
to check links and anchors and write the site to `build/`. Preview that build
with `npm run serve`. The prebuild script copies the installers from
[scripts](../scripts/) and writes their SHA-256 checksums.

## Update a skill page

Edit the source `SKILL.md` under [skills](../skills/) or
[optional-skills](../optional-skills/). From the repository root, regenerate
the pages, catalogues and sidebar, then review the diff.

```sh
cargo run --locked -p hermes-parity-tools -- generate-skill-docs
git diff -- website
```

The separate `check:skills-index` command needs a local
`static/api/skills-index.json`. The Docs workflow leaves the Skills Hub out
of the published site.

## Publish

Pull requests that touch the workflow’s paths build the site for review.
A matching push to `main` or a manual run of the Docs workflow on `main`
deploys the successful build to GitHub Pages.
