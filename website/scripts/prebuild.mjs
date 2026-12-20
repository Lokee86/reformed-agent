#!/usr/bin/env node
// Runs before docusaurus build/start. It copies the installers into the site
// with a SHA-256 file each.
//
// The Skills Hub page, and the extract-skills step that fed it, are left out
// until the page is checked against this port; see the docs-site inventory.
// Restoring it must restore that step and fail the build in CI when it fails.

import { createHash } from "node:crypto";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const scriptDir = dirname(fileURLToPath(import.meta.url));
const websiteDir = resolve(scriptDir, "..");
const repoRoot = resolve(websiteDir, "..");

// llms.txt and llms-full.txt are not generated: generate-llms-txt includes the
// pages excluded from the build (see excludedDocs.ts).

// The installers at the checked-out commit, each with a SHA-256 file, served
// under /install/ (see docs/getting-started/install-scripts.mdx).
const installDir = join(websiteDir, "static", "install");
mkdirSync(installDir, { recursive: true });
for (const name of ["install.sh", "install.ps1"]) {
  const body = readFileSync(join(repoRoot, "scripts", name));
  writeFileSync(join(installDir, name), body);
  const digest = createHash("sha256").update(body).digest("hex");
  writeFileSync(join(installDir, `${name}.sha256`), `${digest}  ${name}\n`);
}
