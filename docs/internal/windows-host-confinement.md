# Windows Host command confinement

Set `FABRO_WINDOWS_APPCONTAINER=1` in the Windows server process environment before starting Fabro to require AppContainer execution for new managed Host workspaces. The worker receives this non-secret setting. Leave it unset or use `0` for ordinary Host operation. Other values cause Host connection to fail.

Use this option for local workflows that can run without network access. The setting applies to the Host provider. Docker and Daytona have their own execution policies. A designated folder cannot be converted into a confined workspace. Use a fresh managed workspace on a volume that supports persistent Windows ACLs. Keep the same setting across resume and prune.

## What Windows enforces

Each workspace has its own AppContainer SID. The launcher requests no network capabilities and checks the suspended workload token before resuming it. Job Objects still govern process lifetime. The worker grants the SID access to a newly created, empty managed directory and sets its integrity level to Low. Explicit sandbox environment variables remain visible to the child. Avoid putting secrets in them.

The registry persists the identity in a version 2 record. Older providers reject that record. Reattaching preserves the identity, including through an observer. When the owner recreates a missing workspace it grants the same SID access to the new directory. Explicit sandbox deletion removes the workspace and its AppContainer profile. Retain the registry for recovery and cleanup. Deleting the registry manually can leave an orphaned profile.

## Scope and limitations

The server, worker and provider process still run as the Windows user. Only workload processes receive the AppContainer token. Host-side file operations are trusted and may accept absolute paths. Windows can grant access to additional resources through existing ACLs. The Host provider continues to report `Isolation::None`. Use a separate isolation boundary for untrusted workflows.

Keep the Windows profile and registry under the control of the trusted operator. Commands that rely on a normal user profile, drive enumeration, inherited shell settings or network access may fail. A failed confined launch never retries as an ordinary process.
