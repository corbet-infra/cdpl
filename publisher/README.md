# The publisher's queue worker

`nixdeploy-publisher.py` serialises content-addressed promotion requests: it verifies an immutable request from the
queue directory, runs `nixdeploy promote` (the configured release runtime) and removes the queue roots only after
nixdeploy has written a durable terminal result. Recovery verifies the signed promotion journal; it never replays queue
entries. It builds and evaluates nothing. Python 3 standard library only; settings are environment variables
(`NIXDEPLOY_PUBLISH_QUEUE`, `NIXDEPLOY_PUBLISH_STATE`, `NIXDEPLOY_MANIFEST_SIGNING_KEY`, `NIXDEPLOY_STORE_ROOT`,
`NIXDEPLOY_RUNTIME`, `NIXDEPLOY_RUNTIME_INTERPRETER`, `NIXDEPLOY_PUBLISH_WATCH_SECONDS`, `NIXDEPLOY_PUBLISH_WATCH_INTERVAL`, `NIXDEPLOY_PUBLISH_POINTER` = `1` puts the origin in pointer mode: a rising generation and the predecessor in the signed channel, see the repository README; `NIXDEPLOY_PUBLISH_ORIGIN_EPOCH` = N declares a recovery after the origin was restored from a backup).

`nixdeploy-publication.sh` is the build side of the same contract: POSIX sh + jq functions that record built artifacts
into a targets file and write the request descriptor the worker reads. The mapping from short build selectors to the
receivers' publication keys is a setting, `NIXDEPLOY_FOREIGN_HOSTNAMES="<selector>=<key> ..."` (and
`NIXDEPLOY_FOREIGN_LEGACY_HOSTNAMES` while a key is renamed).

Tests: `sh publisher/nixdeploy-publisher.test.sh` and `sh publisher/nixdeploy-publication.test.sh` (python3, jq).

Both files are released beside the binary. Folding the worker into the binary as a subcommand is a rewrite of its own
(see the repository README).
