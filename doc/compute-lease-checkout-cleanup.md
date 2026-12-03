# One-off lease checkout cleanup

Contract agreed with Compute-Manager by DM on 2026-12-03. No deployment is
authorized by this change; it joins the pending Owner-approved rollout.

Only the exact `<workdir>/repo` checkout created by `ship.sh` is disposable.
The workdir, its `OWNER.md`, sync/run logs, JUnit, evidence and all other siblings
remain. Siblings such as `repo-main` and `repo-merge` are reported, never removed.
Iteration workspaces retain their checkout on release to preserve their reuse
promise. Their eventual explicit retirement/expiry is a separate lifecycle;
this change introduces no implicit iteration-workspace TTL.

The node setting `checkout_cleanup_grace_hours` is finite and nonnegative,
defaults to zero, and may be fractional. On release the slice stops first.
Before its active record is removed, a durable, private node receipt under
`/var/lib/cm-lease/checkout-cleanup/<lease UUID>.json` retains the released
identity, checkout/workdir inode identities, due time and cleanup result.
Release retries return the same receipt, and a released UUID cannot be granted
again. Existing unsupported, already-released directories without receipts are
not swept or adopted.

After the grace, the existing node reap timer or an exact-ID executor `cleanup`
action completes the job. An active lease using that workdir or a process whose
cwd is in the checkout prevents deletion. Busy cleanup retries after 60 seconds;
permission/identity failures are reported without freeing a live reservation.
The capture and deletion helpers run as the lease user, open every directory
component with `O_NOFOLLOW`, and use descriptor-relative operations. They check
the captured directory identity and reject replacement workdirs/checkouts and
filesystem boundaries. Before deletion the checkout is renamed without
replacement to `.cm-checkout-<lease UUID>` inside that same workdir. Retries can
only delete that captured inode, never a newly created `repo`. Nested symlinks
are unlinked as links; a checkout-root symlink is rejected. No glob selects
deletion targets.

`checkout_logical_bytes` records the original logical size with hardlinked
inodes counted once. `checkout_bytes_freed` counts allocated blocks (512-byte
`st_blocks` units) unlinked at their last hard link, plus removed directories.
An inode hardlinked outside the checkout contributes zero freed bytes. These
are observed unlinked blocks, not a claim about filesystem-wide free-space
delta while unrelated jobs run, or about open descriptors/reflinks. Interrupted
helpers mark accounting incomplete; they never silently turn an unknown
partial result into a complete zero-byte claim.

The API persists the accounting and structured cleanup state on the lease row;
release/cleanup action receipts retain its history. Delayed actions become due
after release, independently of capacity: a released lease stays released while
its cleanup waits or fails. Housekeeping transport failures do not quarantine
compute capacity. Old node receipts remain accepted during the ordered rollout.

Apply SQL migration 047 and deploy API, executor, then the reviewed root-owned
node script/config together with the pending rollout. Leave the existing reap
timer enabled. No manual cleanup of the 19 historical d7 directories is part
of this implementation or its tests.

Validation on 2026-12-03: 161 tests and 16 subtests passed across
`test_compute_lease_node.py`, `test_compute_executor.py` and the real PostgreSQL
`test_compute_api.py`, in booked d7 lease
`064362f3-10a1-4df7-b969-92b9c41874a1`. Coverage includes logical/allocated
hardlink accounting, marker/evidence retention, fractional grace, cwd blocks,
symlink escapes, replaced workdirs/checkouts, reserved-name collisions, partial
cleanup resuming without deleting a fresh repo, iteration reuse, terminal-ID
regrant refusal, delayed API receipts and duplicate/retry handling. Static
lint and compilation passed. No Rust was changed. No deployed node, executor,
API, service or historical checkout was modified.
