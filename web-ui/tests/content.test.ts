import assert from "node:assert/strict";
import { test } from "node:test";
import { getAllDocs, getDocBySlug, slugifyHeading } from "../lib/content/docs.ts";

test("published MDX documentation is readable and has valid navigation", () => {
  const docs = getAllDocs();
  assert.ok(docs.length > 0);

  const slugs = new Set<string>();
  for (const doc of docs) {
    assert.ok(!slugs.has(doc.slug), `duplicate documentation slug: ${doc.slug}`);
    slugs.add(doc.slug);
    assert.ok(doc.title.trim(), `missing title: ${doc.slug}`);
    assert.ok(doc.description.trim(), `missing description: ${doc.slug}`);
    assert.ok(doc.content.trim(), `missing content: ${doc.slug}`);
  }

  const first = getDocBySlug(docs[0].slug.split("/"));
  assert.equal(first.doc?.slug, docs[0].slug);
  assert.equal(first.prev, null);
  assert.equal(first.next?.slug, docs[1].slug);

  const last = getDocBySlug(docs.at(-1)!.slug.split("/"));
  assert.equal(last.next, null);
  assert.equal(getDocBySlug(["missing", "page"]).doc, null);
});

test("headings produce stable anchors without punctuation", () => {
  assert.equal(slugifyHeading("Local Storage & `SQLite`"), "local-storage-sqlite");

  const docs = getAllDocs();
  for (const doc of docs) {
    assert.ok(
      doc.headings.every((heading) => !heading.text.startsWith("#")),
      `code fence headings leaked into navigation: ${doc.slug}`,
    );
  }
});
