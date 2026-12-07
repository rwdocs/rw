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

test("getNavigation advertises only canonical Markdown targets without changing browsing", async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "rw-core-navigation-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const files = {
    "index.md": "# Home\n",
    "guide.md": "# Guide\n",
    "a.md": "---\nkind: domain\nname: billing\n---\n# Billing\n",
    "b.md": "---\nkind: domain\nname: billing\n---\n# Other Billing\n",
    "a/overview.md": "# Overview\n",
    "a/catalog/meta.yaml": "kind: system\n",
    "a/catalog/api.md": "# API\n",
  };
  for (const [file, content] of Object.entries(files)) {
    const source = path.join(root, "docs", file);
    fs.mkdirSync(path.dirname(source), { recursive: true });
    fs.writeFileSync(source, content);
  }
  const site = createSite({ projectDir: root });

  const rootNav = await site.getNavigation();
  assert.deepEqual(rootNav.scope.page, { sectionRef: "section:default/root", subpath: "" });
  assert.deepEqual(
    rootNav.items.map(({ path }) => path),
    ["/a", "/b", "/guide"],
  );
  const [winner, loser, guide] = rootNav.items;
  assert.equal(winner.section.name, "billing");
  assert.deepEqual(winner.page, { sectionRef: "domain:default/billing", subpath: "" });
  assert.equal(Object.hasOwn(winner, "children"), false);
  assert.deepEqual(loser.section, winner.section);
  assert.equal(Object.hasOwn(loser, "page"), false);
  assert.deepEqual(guide.page, { sectionRef: "section:default/root", subpath: "guide" });

  const billing = await site.getNavigation(winner.page.sectionRef);
  assert.equal(billing.scope.path, "/a");
  assert.deepEqual(billing.scope.page, winner.page);
  assert.equal(Object.hasOwn(billing.parentScope, "page"), false);
  const catalog = billing.items.find(({ path }) => path === "/a/catalog");
  assert.equal(catalog.section.kind, "system");
  assert.equal(Object.hasOwn(catalog, "page"), false);
  assert.equal(Object.hasOwn(catalog, "children"), false);
  const catalogNav = await site.getNavigation("system:default/catalog");
  assert.equal(catalogNav.scope.path, catalog.path);
  assert.equal(Object.hasOwn(catalogNav.scope, "page"), false);

  for (const entry of [
    rootNav.scope,
    winner,
    guide,
    billing.scope,
    billing.items.find(({ path }) => path === "/a/overview"),
    catalogNav.items[0],
  ]) {
    const resolved = await site.pagePathFor(entry.page.sectionRef, entry.page.subpath);
    assert.equal(resolved, entry.path.slice(1));
    assert.equal(typeof (await site.getPageMarkdown(resolved)).markdown, "string");
  }
});
