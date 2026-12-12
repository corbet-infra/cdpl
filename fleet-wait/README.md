# fleet-wait

Read-only wait-for-fact tool for the workers of a deployment (polls every 45 s, `FLEET_POLL` to change; default
`--timeout` 7200 s, `FLEET_TIMEOUT` to change). Exit 0 = success (the wait commands print one line), 1 = timeout or failed
gate, 2 = usage, missing setting or bad SHA. SHAs must be full 40 characters and exist in the source checkout
(`rev-parse --verify`), else refused.

    fleet-wait [--timeout SEC] landed <sha>            # the tip you queue-pushed is part of main (exit 1 at once when the queue rejected it)
    fleet-wait [--timeout SEC] converged <host> <sha>  # the converged-nixos.json revision of <host> includes <sha>
    fleet-wait [--timeout SEC] published <sha>         # the signed stable.json revision includes <sha>
    fleet-wait [--timeout SEC] trained <sha>           # every train host runs a commit that includes <sha>
    fleet-wait [--timeout SEC] lock-free <name>        # the lock directory <name> is gone (owner printed while waiting)
    fleet-wait [--timeout SEC] gate <sha> [context]    # forge status success (default context "ci / ci-verdict (push)"); fails at once on failure/error
    fleet-wait ci                                      # ci.yml queue health: last success, cancels since, waiting runs
    fleet-wait [--timeout SEC] ci-green [--after <sha>]  # a ci.yml run succeeded on a commit containing <sha>
    fleet-wait status                                  # one-shot summary

## Settings

Environment variables, or a bash file that sets them: `FLEET_WAIT_CONFIG`, default `${XDG_CONFIG_HOME:-~/.config}/fleet-wait/config`.
An invented example is [`config.example`](config.example).

| Setting | What |
|---|---|
| `FLEET_REPO` | the checkout of the source repository whose commits are deployed (fetched, never changed) |
| `FLEET_FORGE_API` | the forge API base of that repository, `https://<forge>/api/v1/repos/<owner>/<repo>` (gate, ci, ci-green) |
| `FLEET_FORGE_TOKEN_CMD` | a command that prints a read token; it is handed to curl on stdin, never in argv. Empty: anonymous |
| `FLEET_PUBLISHED_URL` | the signed release pointer (`stable.json`) |
| `FLEET_HOST_<name>` | the ssh destination of host `<name>` for `converged <name>` |
| `FLEET_TRAIN_HOSTS` | the ssh destinations `trained` checks, space separated |
| `FLEET_STATE_DIR` | the receiver's state directory on the hosts (default `/var/lib/nixdeploy`) |
| `FLEET_LOCK_ROOT` | the directory of named lock directories for `lock-free` |
| `FLEET_GATE_CONTEXT`, `FLEET_CI_WORKFLOW` | the default status context and the workflow file the CI commands read |

## Reads only, and never as root

The receiver writes `converged-<plane>.json` mode 0644 in a 0755 directory, so the converged revision is read with an
ordinary login (`ssh <user>@<host> jq …`). The tool refuses an ssh destination that logs in as root. Besides that it reads the
release pointer over HTTPS, the forge API, and fetches the local checkout.
