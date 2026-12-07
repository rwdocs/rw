import { test } from "node:test";
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const require = createRequire(import.meta.url);
const { createSite } = require("../index.js");

test("getNavigation distinguishes an omitted scope from an unknown scope", async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "rw-core-navigation-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const docs = path.join(root, "docs");
  fs.mkdirSync(docs);
  fs.writeFileSync(path.join(docs, "index.md"), "# Home\n");
  fs.writeFileSync(path.join(docs, "billing.md"), "---\nkind: domain\n---\n# Billing\n");
  const site = createSite({ projectDir: root });

  assert.equal((await site.getNavigation()).scope.path, "/");
  assert.equal((await site.getNavigation(null)).scope.path, "/");
  assert.equal((await site.getNavigation("domain:default/billing")).scope.path, "/billing");

  for (const sectionRef of ["domain:default/missing", ""]) {
    await assert.rejects(site.getNavigation(sectionRef), {
      code: "InvalidArg",
      message: `Section not found: ${sectionRef}`,
    });
  }
});
