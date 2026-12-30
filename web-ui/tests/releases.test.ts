import assert from "node:assert/strict";
import { test } from "node:test";
import { getPublishedChannels, getReleaseManifests } from "../lib/content/releases.ts";

test("release manifests contain complete, verifiable download metadata", () => {
  const manifests = getReleaseManifests();
  assert.equal(manifests.noctraAi.productId, "noctra-ai");
  assert.equal(manifests.noctraStudio.productId, "noctra-studio");

  for (const manifest of Object.values(manifests)) {
    assert.ok(manifest.channels.length > 0);
    const ids = new Set<string>();

    for (const channel of manifest.channels) {
      assert.ok(channel.id.trim());
      assert.ok(!ids.has(channel.id), `duplicate channel: ${channel.id}`);
      ids.add(channel.id);

      if (channel.published) {
        const url = new URL(channel.downloadUrl!);
        assert.equal(url.protocol, "https:");
        assert.equal(url.hostname, "github.com");
        assert.match(channel.sha256 ?? "", /^[A-F0-9]{64}$/i);
        assert.match(channel.version ?? "", /^\d+\.\d+\.\d+/);
        assert.equal(channel.status, "published");
      } else {
        assert.equal(channel.downloadUrl, null);
      }
    }
  }
});

test("unpublished or incomplete channels are not exposed as downloads", () => {
  const { noctraAi } = getReleaseManifests();
  assert.equal(getPublishedChannels(noctraAi).length, 1);
  assert.equal(
    getPublishedChannels({ ...noctraAi, channels: [{ ...noctraAi.channels[0], downloadUrl: null }] }).length,
    0,
  );
});
