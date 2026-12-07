# Unit lease Phase 1.5: operator setup

This recipe is for a box explicitly approved for the unit class. The candidate
must first pass independent security review and the disposable-VM integration
suite. A valid `unit` section enables unit starts; leave it absent until those
gates pass and the box is approved.

## Dedicated account and directories

The unit user must be separate from both `cmlease` and `lucas`, have no sudo
privileges, no `sudo`, `google-sudoers`, `lxd`, `adm`, or `docker` group, and
no active user manager, runtime directory, or linger. Check that the name and
paths below are unused before creating them; do not repurpose an existing
account or home. These commands are run by the box operator as root:

```sh
getent passwd cmunit && exit 1
getent group cmunit && exit 1
test ! -e /var/lib/cmunit || { echo 'refusing existing /var/lib/cmunit' >&2; exit 1; }
test ! -e /var/lib/cm-lease-outputs || { echo 'refusing existing output root' >&2; exit 1; }
groupadd --system cmunit
useradd --system --gid cmunit --home-dir /var/lib/cmunit --no-create-home \
  --shell /usr/sbin/nologin cmunit
install -d -o cmunit -g cmunit -m 0700 /var/lib/cmunit
install -d -o cmunit -g cmunit -m 0700 /var/lib/cm-lease-outputs
loginctl disable-linger cmunit
```

Each configured output root must already exist, belong to `cmunit`, and have
mode 0700 or stricter. Every ancestor of that root must be root-owned, not
group/world-writable, and have no extended access or default ACL. The same
no-writable-ancestor and ACL rule applies to the private home. Output roots
must not overlap or be under `/home` or `/run`. Use distinct fresh `mkdirs`
trees in each unit spec; the working directory must be inside one of them.
Unit-stage files, stdout, and stderr stay inside the configured roots. Paths
used for bind mounts cannot contain whitespace, colon, or backslash.

If a credential is separately approved, first refuse a reused directory or
unrelated files, then install a root-owned mode 0600 file under the
root-controlled 0700 credential directory. Do not print its contents:

```sh
test ! -e /etc/cm-lease/credentials || { echo 'refusing existing credential directory' >&2; exit 1; }
install -d -o root -g root -m 0700 /etc/cm-lease/credentials
install -o root -g root -m 0600 /path/to/approved-replica_ro.env \
  /etc/cm-lease/credentials/replica_ro.env
find /etc/cm-lease/credentials -mindepth 1 -maxdepth 1 -type f \
  ! -name replica_ro.env -print -quit | grep -q . && exit 1
```

The example below names a file already installed by the operator; the node
reads only the path during validation.

## Node configuration and route

Add this box-specific section to the existing root-owned `/etc/cm-lease.json`:

```json
"unit": {
  "user": "cmunit",
  "credentials": {"replica_ro": "/etc/cm-lease/credentials/replica_ro.env"},
  "output_roots": ["/var/lib/cm-lease-outputs"],
  "max_units_per_lease": 4
}
```

Use an empty `credentials` object where none are approved. On the node, as
root, run the configuration preflight before opening the agent route:

```sh
sudo -n /usr/local/bin/cm-lease unit-preflight
```

It returns the user, output roots, credential names, and `sandbox_ready`;
credential contents are never returned. A nonzero result includes the reason
for a refusal. `sandbox_ready` confirms configuration validation, not review
or a root VM gate. In particular, failures to verify sudo
policy, account groups, linger, user-manager state, directory ownership/modes,
ACLs, or credential permissions are closed refusals.

After approval, install the following **box-specific** sudoers line for the
agent account, using `visudo` and the existing deployment process:

```sudoers
cmlease ALL=(root) NOPASSWD: /usr/local/bin/cm-lease unit-start *, /usr/local/bin/cm-lease unit-status *, /usr/local/bin/cm-lease unit-stop *, /usr/local/bin/cm-lease unit-read *
```

Keep the management account's existing grant/release/extend/status/probe
route. Run the post-install no-op unit smoke test, check that the service is
in the lease slice and that its timeout and resource limits are effective,
then verify stop, release, and probe. Do not use the `lucas` account as
`unit.user`, including on a whole-box lease.
