# d7 lease access through IAP and OS Login (plan only)

Prepared 2026-12-04 for swarm-focused-design #117, after Owner approved the
pilot recommendations. **No node, IAM, metadata, firewall or key changes have
been made.** Compute-Manager owns the rollout; pool widening to df2, df1 and
d6 is separate. This plan covers `integ-devbox7-20261028`, project
`prediction-market-scalper`, zone `us-east4-b`, only.

Target: all lease SSH reaches d7 port 22 through an authenticated IAP tunnel;
OS Login maps approved Google identities to distinct Unix accounts. Executor
management and agent job execution remain separate. There is no requirement
to change repositories, data paths, PostgreSQL, trader, codex-lb or other VMs.

## Inventory and prerequisites

Before writing anything, the operator records the following into a private,
labelled rollback directory. Keep secrets out of chat and the repository.

1. Export instance description/metadata, project common metadata, the instance
   IAM policy, applicable project IAM bindings and effective firewall rules:

   ```sh
   gcloud compute instances describe integ-devbox7-20261028 --project=prediction-market-scalper --zone=us-east4-b --format=json
   gcloud compute project-info describe --project=prediction-market-scalper --format=json
   gcloud compute instances get-iam-policy integ-devbox7-20261028 --project=prediction-market-scalper --zone=us-east4-b --format=json
   gcloud projects get-iam-policy prediction-market-scalper --format=json
   gcloud compute instances network-interfaces get-effective-firewalls integ-devbox7-20261028 --project=prediction-market-scalper --zone=us-east4-b --network-interface=nic0 --format=json
   ```

   Redirect to private files, rather than dumping metadata into a transcript.
   Resolve the instance's numeric ID, internal IP, network/subnet, tags,
   attached service account and existing SSH allow sources from that export.
   Inspect hierarchical firewall policies too: an instance allow/deny rule
   alone does not override a higher-priority organizational rule.
2. Inventory **current d7 users and automation** with Compute-Manager and
   owners: lucas SSH aliases, cm-sessions executor, cm-manager returned run
   prefixes, lq's remaining d7 users, file-copy/result collection, monitoring
   and human maintenance. Record which require a shell, file transfer or
   management. Do not assume all old d7 SSH users were lease users. Give each
   owner the new command and a canary window before removing their old route.
3. Freeze new d7 admission and let its leases/lq work drain. Keep an existing
   maintenance SSH session open and verify an independent operator recovery
   route (serial console or another approved channel). Preserve the exact
   old metadata values, including whether a key was absent, sudoers, sshd
   config, firewall rule names/priorities and executor/run-prefix configs.
4. Complete the [executor-key installation review](compute-lease-key-install.md)
   first. For OS Login, replace its temporary local management username with
   the POSIX username returned by the executor Google identity's OS Login
   profile; do not guess it or reuse lucas's Google/SSH identity. OS Login
   keys cannot carry authorized_keys forced-command options, so install an
   sshd `Match User <executor-posix-name>` `ForceCommand`/`DisableForwarding`
   policy and matching management-only sudoers for that exact account.
   Agent OS Login accounts receive only `cm-lease run` sudo access.
5. A separately reviewed prerequisite code change must let `style: ssh`
   accept the OS Login POSIX username and an explicit, root-owned IAP proxy
   route. The current key-split route deliberately fixes
   `user: cmlease-executor` and `-F /dev/null`, with no proxy configuration;
   copying it unchanged would bypass the target route or fail after cutover.
   Do not implement or activate that extension as part of this plan-only task.

## Stage identities and the tunnel before closing old access

1. Select the approved Google principals for humans, the agent-run path and
   executor. Prefer a dedicated executor service account; an operator with
   `roles/iam.serviceAccountTokenCreator` may impersonate it from the
   dedicated local executor user. Avoid downloadable service-account JSON
   keys. Restrict the local credential/impersonation route from agent UIDs.
   Pin that principal in the future executor service environment/config.
2. Grant the named principals `roles/iap.tunnelResourceAccessor` **on d7's IAP
   tunnel resource**, and `roles/compute.osLogin` on d7. Use
   `roles/compute.osAdminLogin` only for named maintenance humans, not agents
   or the executor. If required by the VM's attached service account, grant
   `roles/iam.serviceAccountUser` only on that service account; external
   organization users also need `roles/compute.osLoginExternalUser` at the
   organization. Verify effective inherited grants before adding bindings.
   Example for each reviewed `PRINCIPAL` (`user:...` or `serviceAccount:...`):

   ```sh
   gcloud iap tcp add-iam-policy-binding integ-devbox7-20261028 --project=prediction-market-scalper --zone=us-east4-b --member="$PRINCIPAL" --role=roles/iap.tunnelResourceAccessor
   gcloud compute instances add-iam-policy-binding integ-devbox7-20261028 --project=prediction-market-scalper --zone=us-east4-b --member="$PRINCIPAL" --role=roles/compute.osLogin
   ```

   Record each added binding for selective rollback. Do not replace a whole
   shared policy from an old snapshot or grant project-wide SSH just to make
   a canary work.
3. Add a d7-specific network tag (for example `cm-d7-iap-ssh`) and an ingress
   allow rule scoped to that tag, source `35.235.240.0/20`, TCP 22, with a
   reviewed priority preceding any new d7 SSH deny rule. Use the inventoried
   network in `D7_NETWORK`:

   ```sh
   gcloud compute instances add-tags integ-devbox7-20261028 --project=prediction-market-scalper --zone=us-east4-b --tags=cm-d7-iap-ssh
   gcloud compute firewall-rules create cm-d7-allow-iap-ssh --project=prediction-market-scalper --network="$D7_NETWORK" --direction=INGRESS --priority=900 --action=ALLOW --rules=tcp:22 --source-ranges=35.235.240.0/20 --target-tags=cm-d7-iap-ssh
   ```

   First verify these names/priorities are unused and effective. If existing
   network policy needs different priorities, record the exact reviewed
   values before execution. Keep the old SSH access during these tests.
4. Test a **new** `gcloud compute ssh ... --tunnel-through-iap` connection
   from every source host. Confirm the expected identity, destination and
   host-key fingerprint; do not infer success from an already-open session.
   IAP authorization failures and OS Login failures are separate checks.

## Enable OS Login and switch all callers

1. At instance scope only, set `enable-oslogin=TRUE`; record inherited
   `enable-oslogin-2fa` behavior first. Do not change project metadata or
   impose interactive 2FA on unattended service principals. Preserve
   existing metadata SSH keys for rollback rather than deleting them now:

   ```sh
   gcloud compute instances add-metadata integ-devbox7-20261028 --project=prediction-market-scalper --zone=us-east4-b --metadata=enable-oslogin=TRUE
   ```

   If the node's guest environment lacks functioning OS Login NSS/PAM,
   stop and roll back rather than improvising a host-auth change.
2. For each principal, use `gcloud compute os-login describe-profile`
   (executor: `--impersonate-service-account=<approved-email>`) to obtain the
   actual POSIX username. Stage the future executor's dedicated public key
   in **that principal's** OS Login profile with an explicit expiry using
   `gcloud compute os-login ssh-keys add --key-file=<public-key-file>
   --ttl=1h` plus its impersonation flag. Renew before expiry through the
   dedicated service identity; never publish a private key. Verify renewal
   and recovery on expiry before unattended activation.
3. Replace SSH and sudoers match names with those measured usernames. Validate
   `sshd -t` and `visudo -cf` before a reload. Confirm no residual local
   authorized_keys account bypasses OS Login; remove/restrict only inventoried
   d7 lease-path entries after canary success. Keep a separately approved
   maintenance recovery route, not an agent-accessible local backdoor.
4. Update the future executor route to OpenSSH with its explicit key and
   `IdentityAgent=none`, plus a fixed IAP `ProxyCommand` invoking:

   ```sh
   gcloud compute start-iap-tunnel integ-devbox7-20261028 22 --project=prediction-market-scalper --zone=us-east4-b --listen-on-stdin --verbosity=warning
   ```

   Add the dedicated executor impersonation flag when that identity is used.
   Pin host-key verification to the reviewed d7 host key. The new SSH route
   must not import the shared agent SSH config or fall back to another key.
5. Review d7's API `run_argv` as an **agent** route, for example
   `gcloud compute ssh <agent-posix-name>@integ-devbox7-20261028
   --project=prediction-market-scalper --zone=us-east4-b --tunnel-through-iap`.
   It must not expose the executor identity/key. Verify API-returned prefixes
   on cm-sessions and cm-manager. Restart only the coordinated executor;
   API/pool config reload behavior must be verified by the deployer.

## Close direct SSH and verify

After every current user passes a fresh IAP/OS Login connection, add a
d7-tag-scoped deny rule for TCP 22 from `0.0.0.0/0` (and `::/0` if IPv6 is
enabled), priority 901, behind the 900 IAP allow. This prevents a broad default
allow rule from retaining direct d7 access without changing other instances.
Confirm the effective firewall evaluation actually selects these priorities;
an existing higher-priority rule must be resolved before declaring completion.
Do not remove shared firewall rules or d7's external IP as a shortcut.

Validate fresh direct SSH is refused; fresh IAP/OS Login succeeds for approved
principals and fails for an unapproved canary principal. Exercise one disposable
lease end to end: request, bound run, result collection, extension and release.
Verify agents cannot manage leases or read the executor key; executor cannot
get a shell/run jobs; receipt-based purge still works as management. Inspect
IAP/OS Login audit evidence and executor health, then restore admission and
observe a full expiry/reap cycle. Existing successful TCP sessions alone are
not evidence that the new route works.

## What changes for current users

| Current user/path | After cutover |
| --- | --- |
| Plain `ssh d7` / scp via current agent key | Use an approved Google identity, measured POSIX username and IAP tunnel; update aliases and transfer commands. Direct TCP 22 is refused. |
| Existing CM session without compute tools | Use `cm-lease-client`; its local Session RPC is unchanged. Execute only the newly returned agent run prefix. |
| Agent using `sudo cm-lease grant/status/release` | Refused. Request/status/extend/release go through CM; only the returned `run` command is allowed on the node. |
| Executor on cm-sessions | Dedicated local Unix user, distinct Google/SSH identity, expiring OS Login key, fixed IAP route, management-only forced command. |
| lq / human jobs and result collection | Coordinate drain and update each inventoried route; file access remains scoped to its existing authorized account. No automatic data migration. |
| Unapproved old SSH/metadata key holders | Lose new SSH sessions to d7; must request the appropriate OS Login/IAP role through the operator. |

OS Login can change home-directory/UID mapping. Preflight who owns the current
home and lease artifacts and explicitly plan read/transfer access; do not chown,
move or inspect private user data as part of this task. Lease jobs keep the
separate `cmlease` account and their existing paths. All secrets and production
service access remain outside lease jobs.

## Rollback

Freeze d7 admission. Stop the new executor without releasing uncertain
reservations. Through the held maintenance/recovery session:

1. Remove only the new d7 deny rule first, restoring the previous reachability.
2. Restore the previous instance `enable-oslogin` value exactly; if it was
   absent, remove the instance override with `remove-metadata --keys=enable-oslogin`.
   Leave project metadata untouched. Restore the saved SSH/forced-command and
   sudoers entries and validate both configurations before reload.
3. Restore the previous executor/run-prefix configuration and start exactly
   one executor. Verify old access with a fresh connection, inventory and
   status; account for every active/uncertain lease before restoring admission.
4. Remove only IAM bindings, OS Login keys, IAP allow/deny rules and tags added
   by this rollout, after the old route is proven. Do not revert unrelated
   concurrent IAM edits. Revoke the dedicated key if abandoned.
5. Preserve receipts, audit evidence, rollback snapshots and artifacts under
   review; update their OWNER.md and size. No workdir purge, pool widening,
   other VM change or production-service operation belongs to rollback.
