# Dedicated executor SSH identity: installation runbook

Prepared for swarm-focused-design #117, Owner's 2026-12-04 approval of the
d7 pilot recommendations. **Nothing in this runbook has been installed.**
Compute-Manager coordinates the deploy window and node selection; separate
Owner authorization is required to apply account, key, unit or sudoers changes.
The d7 IAP/OS Login migration has its own [plan](d7-lease-access-plan.md).

The local and remote management account is `cmlease-executor`. The lease job
account is `cmlease`; agents connect as the existing `lucas` account and may
invoke only `cm-lease run`. The private management key must belong to a
different Unix user from agents: another filename under lucas's home would
not separate access. Do not reuse, copy or expose any agent key.

## Prepare the executor host

1. Stop admission and drain leases through Compute-Manager. Record the old
   executor config, unit, enabled-box state and node sudoers as rollback
   evidence in an operator-only directory with OWNER.md. Do not print the
   environment file or any credentials.
2. A human/operator creates the dedicated local system account and private
   state directory, then generates a **new** key locally. These are future
   installation commands, not instructions for an agent to run now:

   ```sh
   sudo useradd --system --home-dir /var/lib/cm-compute-executor --shell /usr/sbin/nologin cmlease-executor
   sudo install -d -o cmlease-executor -g cmlease-executor -m 0700 /var/lib/cm-compute-executor
   sudo install -d -o cmlease-executor -g cmlease-executor -m 0700 /var/lib/cm-compute-executor/ssh
   sudo -u cmlease-executor ssh-keygen -q -t ed25519 -N '' -f /var/lib/cm-compute-executor/ssh/id_ed25519
   sudo install -d -o root -g cmlease-executor -m 0750 /etc/cm-compute-executor
   sudo install -o root -g root -m 0755 scripts/cm-compute-executor /usr/local/bin/cm-compute-executor
   sudo install -o root -g root -m 0644 deploy/cm-compute-executor.system.service /etc/systemd/system/cm-compute-executor.service
   ```

   Label the state directory with OWNER.md (operator, creation date, purpose,
   keep: key and service state, delete-after: executor retirement). Transfer
   only the public key to the node installer through an approved channel.
   Never post either key in chat or test output.
3. Provision `/etc/cm-compute-executor/environment`, root-owned mode 0600,
   with the reviewed API endpoint/token and
   `CM_COMPUTE_EXECUTOR_CONFIG=/etc/cm-compute-executor/config.json`.
   Systemd reads the environment before dropping privileges. The account
   must have no agent session, login shell, sudo, group access to lucas's
   private files, or permission to modify the installed program/config.
4. Install a reviewed copy of `deploy/cm-compute-executor.example.json` as
   root-owned mode 0644 `config.json`. Use only the approved node's verified
   internal DNS name or address in `host`, `style: "ssh"`, the new key path,
   and a root-owned, non-writable known_hosts file. Independently verify the
   node host-key fingerprint before installing it; do not trust an unverified
   ssh-keyscan result. The example has only d7 and `cutover_ready: false`.
   Adding df2/df1/d6 remains Compute-Manager's separately coordinated work.
5. The system unit reads the existing lq driver directory through a read-only
   bind at `/run/cm-compute-executor/lq`. Verify that the dedicated account
   can read driver files there (review any minimal read/search ACL needed)
   but cannot modify them. `local_drained` refuses enablement when the
   directory is unavailable. Do not substitute a stale copy of the drivers.
   This also needs host `ps` visibility; `ProtectHome=yes` prevents access to
   lucas's ordinary home files.

## Prepare each approved node

1. Create `cmlease-executor` as a locked-password SSH account with `/bin/sh`
   for sshd's forced-command invocation, no home writable by agents, and no
   supplementary groups. Keep it distinct from `cmlease`. Install the node
   script and forced command root-owned:

   ```sh
   sudo install -o root -g root -m 0755 scripts/cm-lease /usr/local/bin/cm-lease
   sudo install -o root -g root -m 0755 scripts/cm-lease-executor-ssh /usr/local/libexec/cm-lease-executor-ssh
   ```

2. Add only the new public key to a root-owned authorized_keys file for this
   account, with options
   `restrict,command="/usr/local/libexec/cm-lease-executor-ssh"` before the
   public-key fields. Disable password/interactive login. Alternatively use
   an sshd `Match User cmlease-executor` block with the same `ForceCommand`,
   `DisableForwarding yes` and `PermitTTY no`. Validate with `sshd -t` before
   reloading. The wrapper executes an argv directly; it accepts only the
   generated `sudo -n /usr/local/bin/cm-lease <management action>` prefix.
   It provides no interactive shell or `run` route.
3. Review `deploy/cm-lease.sudoers.example` with `visudo -cf`. Replace every
   old unrestricted `lucas ... cm-lease *` grant; merely adding a run-only
   line leaves the old management permission effective. Check effective
   `sudo -l` and other sudoers files/groups too. Agents receive only the fixed
   `run --lease-id` action; management receives the enumerated actions.
   The root reap timer needs neither SSH nor an agent sudo grant.
4. Keep `/etc/cm-lease.json`, the state/cleanup receipt directories, programs,
   SSH policy and sudoers root-owned. Use the non-root `cmlease` job user,
   `/home/cmlease/work` and `/home/cmlease/owners` as in the node example.
   Do not change an existing node's root or migrate workdirs while leases or
   cleanup receipts reference it. Preserve `/var/lib/cm-lease/checkout-cleanup`
   and `/var/log/cm-lease.log` across upgrades.

## Verify and activate in a separate deployment

On a drained approved node, the operator tests that the new executor can
drain-check, grant, status, extend, probe and release a disposable lease;
then tests a released disposable workdir purge. Confirm the old agent route
can run that lease while active, and is denied grant/status/extend/release/
cleanup/purge/reap and arbitrary sudo. Confirm the executor key cannot get a
shell, run a job or forward a port/agent. As lucas, reading the local private
key must fail. These checks do not authorize changing any other user's data.

Disable the old **user** executor before starting the new **system** unit;
never leave two executors running. Reload systemd, start the new unit, review
its pre-enable inventory and logs, and only then let Compute-Manager restore
admission. The SSH builder sets `-F /dev/null`, `IdentitiesOnly=yes`,
`IdentityAgent=none`, `ForwardAgent=no`, strict host-key checking and an
explicit private key. A key/transport error retains reservations. Legacy
gcloud route files remain supported for a staged rollback; they do not confer
the new separation and should not remain after a successful cutover.

## Rollback and rotation

Freeze admission, drain or retain every uncertain reservation, stop the new
system unit and restore the saved configuration/unit/sudoers only with the
operator's explicit approval (restoring broad agent management is a security
rollback). Restart one executor, verify inventory, then restore admission.
Keep receipt/audit files and evidence. Do not purge workdirs as rollback.
Remove the new public-key grant and revoke its local private key after the
rollback is confirmed. Rotation uses a second new key, verifies its restricted
route, switches the executor file, then removes the previous public key.

## Shell helper installation

The helper is independent of MCP and uses Python's standard library only:

```sh
install -m 0755 scripts/cm-lease-client ~/.local/bin/cm-lease-client
cm-lease-client request --cpus 2 --mem-gb 16 --duration 300 --purpose 'unit tests'
cm-lease-client status --lease-id LEASE_UUID
cm-lease-client extend --lease-id LEASE_UUID --duration 60
cm-lease-client release --lease-id LEASE_UUID
```

Run it inside the existing CM session's shell. It reads only the allowlisted
session ID/socket values from its same-UID kernel parent chain, rejects
conflicting ancestors and PID changes, and requires the live daemon's ping to
echo the identity. It never reads an operator token or accepts a caller ID.
This preserves CM's existing shared-Unix-user Session RPC trust boundary;
it is not authentication between hostile processes with the same Unix UID.
Detached shells, unreadable ancestry and non-CM terminals fail closed.
