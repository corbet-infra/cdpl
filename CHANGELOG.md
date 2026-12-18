# Changelog

## Unreleased

- receiver: `manifest.sources`, a list of manifest sources tried in order (http(s) URL, `file://` URL or absolute path); the first source whose bytes fetch and verify decides. `manifest.url` stays as the single-source spelling.

## 0.1.0

- `nixdeploy`: publisher and receiver in one static binary.
- `publisher/`: the queue worker and the descriptor helpers.
- `fleet-wait/`: the read-only wait-for-fact tool, every fleet fact a setting.
