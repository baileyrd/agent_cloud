# Install runbook

Run on the Fedora host over SSH. Each phase ends with a checkpoint; do not continue
until it passes. Package names and containerd config syntax **[unverified]** against
current upstream docs: the Kata install pages found while researching were older release
branches. Verify before copy-pasting.

## Phase 0: Prepare the host

```bash
sudo dnf upgrade -y && sudo reboot
grep -cE 'vmx|svm' /proc/cpuinfo && ls -l /dev/kvm
sudo dnf install -y qemu-kvm libvirt-daemon-kvm
sudo virt-host-validate qemu
```

**Checkpoint:** `/dev/kvm` exists and `virt-host-validate` passes the KVM and cgroup checks.
If the CPU flags are present but `/dev/kvm` is missing, enable VT-x / AMD-V (SVM) in the
BIOS. If the server is itself a VM, enable nested virtualization on the hypervisor
(Proxmox: CPU type `host`).

## Phase 1: Install containerd and Kata

```bash
sudo dnf install -y containerd
dnf search kata
sudo dnf install -y kata-containers   # if Fedora packages it
```

If the package is missing or stale, use the upstream release tarball:

```bash
sudo ln -sf /opt/kata/bin/containerd-shim-kata-v2 /usr/local/bin/
sudo ln -sf /opt/kata/bin/kata-runtime /usr/local/bin/
kata-runtime check
```

**Checkpoint:** `kata-runtime check` reports the system can run Kata.

## Phase 2: Wire containerd to Kata

```bash
sudo mkdir -p /etc/containerd
containerd config default | sudo tee /etc/containerd/config.toml >/dev/null
```

Add a runtime handler with `runtime_type = "io.containerd.kata.v2"`. The table path
differs between containerd 1.x and 2.x, so inspect the generated file before editing.

```bash
sudo systemctl enable --now containerd
```

## Phase 3: Prove the isolation

```bash
uname -r
sudo ctr image pull docker.io/library/busybox:latest
sudo ctr run --runtime io.containerd.kata.v2 --rm -t \
  docker.io/library/busybox:latest kata-test uname -r
```

**Checkpoint:** the two kernel versions differ. If SELinux blocks the run, read the
denials with `sudo ausearch -m avc -ts recent`; do not disable SELinux as a first fix.

## Phase 4: Build the agent images

Build with podman, import into containerd.

- **Desktop layer:** [images/agent-desktop](../images/agent-desktop/README.md), built on the shell
  image: Xorg with the dummy driver, Xfce and Chromium under a managed policy. The streaming layer
  comes with the open part of [ADR-006](decisions.md).
- **Shell layer:** [images/agent-shell](../images/agent-shell/README.md): unprivileged user, agent
  harness, git, language toolchains.

```bash
scripts/build-images.sh                       # builds both and imports them into containerd
sudo ac-ctl --image localhost/agent-desktop:dev --network create d1
sudo scripts/desktop-smoke.sh d1
```

The Xorg config is [images/agent-desktop/xorg.conf](../images/agent-desktop/xorg.conf) and the Chromium
policy [images/agent-desktop/chromium-policy.json](../images/agent-desktop/chromium-policy.json), installed
at `/etc/chromium/policies/managed/agent.json`. DevTools are off in it (decided; see the image's README).

An agent keeps the image it was created from: `ac-ctl create` and an API create record it in
`$AC_DATA/state/images`, and every resume and fork boots from it, whatever `AC_IMAGE` says. With
the gateway running, allowlist the desktop image in `gateway.env`
(`AC_IMAGES=desktop=localhost/agent-desktop:dev`) and create with `{"image":"desktop"}` instead of
stopping the gateway for `ac-ctl`. An agent created before this record existed boots on `AC_IMAGE`:
destroy it (the workspace stays) and create it again with its image.

**Bigger agents (ADR-033).** A large build (a big Rust workspace with LTO) does not fit the default 2048 MiB
guest ([sizing.md](sizing.md#bigger-builds-1059)). List bigger sizes in `gateway.env`, such as
`AC_MEMORY_SIZES=big=6144`, and create with `{"memory":"big"}` (or the MCP `create_agent` tool's `memory`).
The size is recorded in `$AC_DATA/state/memory` and in state backups; resume and fork keep it, admission
counts the agent at that size, and its `memory.max` is the size plus the overhead `AC_AGENT_MEMORY_MIB` gives a
default guest, scaled with the size (2560 − 2048 = 512 here, so 512 × 3 over 6144: 7680). The gateway refuses to start unless Kata's
`enable_annotations` allows `default_memory` (Fedora's package allows every annotation, `[".*"]`) and every
size is within `default_maxmemory`. `ac-ctl create` makes default-sized agents only.

**Checkpoint:** `scripts/desktop-smoke.sh` ends with `PASS`: `xrandr` shows `DUMMY0`; Xorg, xfce4-session and
xfwm4 run as `agent`; chrome://policy shows the managed policies in effect; and guest used memory and the sandbox
cgroup's `memory.current` are both at most 2 GiB at idle.

## Phase 5: Decide the pod shape

See [ADR-004](decisions.md). Start with one container per agent running both stacks under a
supervisor (supervisord or s6). Move to two containers in one pod only if you need the split.

## Phase 6: Control plane

```bash
curl -fsSL https://tailscale.com/install.sh | sh && sudo tailscale up
```

Build the gateway, spawner and session store (module boundaries in
[architecture.md](architecture.md)). Put the gateway behind HTTPS on the tailnet only (ADR-024; see
*HTTPS on the tailnet* under Host services).

## Phase 7: Lock it down

Work through the checklist in [security.md](security.md): egress rules, per-agent
CPU/memory/disk limits, secrets handling, no sudo and no containerd socket for the agent
user, backups.

## Phase 8: End-to-end test

1. Spawn one agent, send a prompt through the gateway, open the desktop stream, take over the
   mouse, then destroy it.
2. Confirm the workspace survives `DELETE /api/v1/agents/{id}` and is removed by `DELETE ...?purge=true`
   (checked on BaileyServ 2026-10-19: destroy, re-create, file still there; purge, directory gone).
3. Confirm a second agent cannot see the first one's files.
4. Measure capacity: `sudo scripts/capacity-bench.sh --estimate`, then without `--estimate` (about 25 min,
   guarded by abort thresholds; it creates and purges `bench-*` agents only). Results: [sizing.md](sizing.md).
   For real builds: `sudo scripts/real-build-bench.sh matrix`, then `concurrent --sizes <MiB>` (about 45 and
   15 min; `rb-*` agents only, from a measurement-only image with a toolchain, see the script's header).

## Rough effort

Phases 0-3: an hour or two if KVM cooperates. Images and spawner: most of a weekend for a
first version. Phases 7-8 are what make it safe to leave running.

## Fedora 44 notes (verified on BaileyServ, i5-3550, 2026-10-18)

Phases 0-3 worked with these changes. Each was found by failure; `scripts/m0-smoke.sh` is the check.

1. **Enable VT-x in firmware.** Symptom: no `vmx` flag, no `/dev/kvm`. On the Gigabyte UEFI BIOS it is
   BIOS Features, Intel Virtualization Technology = Enabled; then cold-boot.
2. **Install Kata from Fedora:** `sudo dnf install -y kata-containers containerd`, then
   `sudo systemctl enable --now containerd`. Persist the vhost modules (one per line; `modprobe a b c`
   treats `b` and `c` as parameters, not modules):
   `printf 'vhost\nvhost_net\nvhost_vsock\n' | sudo tee /etc/modules-load.d/kata.conf`.
   Run `sudo kata-runtime check` (needs root).
3. **Cap guest memory on old CPUs.** Symptom: `qemu-system-x86_64: Address space limit ... phys-bits too low (36)`.
   Ivy Bridge CPUs address only 36 bits (64 GiB); Kata's default `default_maxmemory = 0` (all host RAM, plus
   hotplug room) overflows it. Copy the packaged config and cap it (it also bounds any one agent's growth):
   ```
   sudo mkdir -p /etc/kata-containers
   sudo cp /usr/share/kata-containers/defaults/configuration.toml /etc/kata-containers/configuration.toml
   sudo sed -i 's/^#\?default_maxmemory *=.*/default_maxmemory = 8192/' /etc/kata-containers/configuration.toml
   sudo sed -i 's/^#\?default_memory *=.*/default_memory = 2048/' /etc/kata-containers/configuration.toml   # measured enough, sizing.md
   sudo sed -i 's/^#\?default_vcpus *=.*/default_vcpus = 2/' /etc/kata-containers/configuration.toml
   ```
   `sudo ac-ctl tune --apply` makes these three edits from the host's facts ([below](#host-settings-ac-ctl-doctor-and-ac-ctl-tune-adr-014)).
4. **Repair the guest initrd.** Symptom: `timed out connecting to vsock`; booting the initrd by hand shows
   `kata-agent: error while loading shared libraries: libseccomp.so.2`. Run `sudo scripts/fix-kata-initrd.sh`
   and re-run it after any kernel update that regenerates the initrd.

   **Kernel updates (#1669).** Kata boots the host kernel through `/var/cache/kata-containers/vmlinuz.container`,
   a symlink into `/lib/modules/<version>/`. Once a kernel update removes that version, every create and resume
   fails with `file /var/cache/kata-containers/vmlinuz.container does not exist`, and nothing regenerates it:
   Fedora's `kata-osbuilder-generate.service` is only wanted by kubelet. `scripts/kata-image.sh` regenerates the
   image for the running kernel (`kata-osbuilder.sh -c`) and re-applies `fix-kata-initrd.sh` when needed; it is
   quick when nothing changed. Run it at every boot, before the gateway:
   ```sh
   sudo install -d /usr/local/libexec/agent-cloud
   sudo install -m 0755 scripts/kata-image.sh scripts/fix-kata-initrd.sh /usr/local/libexec/agent-cloud/
   sudo install -m 0644 deploy/ac-kata-image.service /etc/systemd/system/
   sudo systemctl daemon-reload && sudo systemctl enable --now ac-kata-image.service
   ```
   `ac-ctl doctor` reports a missing guest kernel as an error (`prereq.kata_kernel`), and so does
   `scripts/post-reboot-check.sh`, which runs it.
5. **The guest kernel equals the host kernel.** Fedora's package boots the host's own kernel image as the guest
   kernel, so `uname -r` matches. Proof of a VM is the `hypervisor` CPU flag and a fresh uptime, which the
   smoke test checks.

6. **Networked agents** need `sudo dnf install -y containernetworking-plugins`, the agent firewall and the
   egress proxy, both installed as boot-time units in [Host services](#host-services).
7. **Developing on the host:** Fedora's `cargo` does not include clippy or rustfmt:
   `sudo dnf install -y clippy rustfmt`.
8. **Never pipe or redirect a file into `ctr task exec` (or an attached `ctr run`) against a live agent.**
   Without `-t`, `ctr` never passes stdin EOF to the guest, and when the host side of a pipe or file reaches
   EOF while the guest process lives, the Kata shim blocks every other call on that task: new execs fail with
   `context deadline exceeded` and the agent drops out of `ctr task ls`. SIGTERM does not help (`ctr` forwards
   it through the stuck shim); SIGKILL of that `ctr` client does. **`< /dev/null` is not safe either**: its EOF
   comes at once, while the guest process still runs, so every such exec is a race (measured 2026-10-21: 125
   execs of `sh -c 'sleep 0.2; echo x' </dev/null` and the 126th wedged a1; 200 with stdin held open did not).
   Hold stdin open instead, from a FIFO that a background `sleep` keeps open:
   `mkfifo /tmp/hold; sleep 100000 > /tmp/hold & ctr ... task exec ... < /tmp/hold` (kill the `sleep` once no
   exec runs). The gateway's `exec_once` holds a pipe open the same way, and `scripts/post-reboot-check.sh` uses
   the FIFO. To run a script, copy it into the workspace and run it there. (Measured 2026-10-20: `printf x |
   ctr task exec ... cat` wedged; this caused an earlier a1 freeze the same day.)
9. **Size `/dev/shm` for the guests.** Kata keeps each guest's RAM in a file under `/dev/shm`
   (`memory-backend-file,mem-path=/dev/shm`). The default size is half of RAM; when it fills, guests die with
   `kvm run failed Bad address` while RAM is still free (measured, [sizing.md](sizing.md)). Make it MemTotal
   minus an 8 GiB host reserve, in [`deploy/dev-shm.fstab`](../deploy/dev-shm.fstab). (`sudo ac-ctl tune --apply` adds or
   updates the line from MemTotal; it prints the remount instead of running it.) Recompute `size=` for
   another host with `awk '/MemTotal/ {printf "%dM\n", $2/1024 - 8192}' /proc/meminfo`, then:
   ```
   findmnt /dev/shm                                         # note its options; keep them in the line
   findmnt --verify --tab-file deploy/dev-shm.fstab         # the line parses
   sudo cp -a /etc/fstab /etc/fstab.ac-bak
   grep -v '^#' deploy/dev-shm.fstab | sudo tee -a /etc/fstab >/dev/null
   sudo findmnt --verify                                    # the whole fstab still parses
   sudo mount -o remount,size=15717M /dev/shm               # live; at boot systemd-remount-fs applies fstab
   findmnt /dev/shm; df -h /dev/shm
   ```
   Running guests are unaffected by a remount that grows it. The gateway's admission control (ADR-012) reads the
   new size at once. To undo: `sudo cp -a /etc/fstab.ac-bak /etc/fstab` (or delete the `/dev/shm` line) and
   `sudo mount -o remount,size=50% /dev/shm`. `systemd-fstab-generator` makes no unit for `/dev/shm` (it leaves
   kernel API filesystems to `systemd-remount-fs.service`), so there is no `dev-shm.mount` to check; only a
   reboot exercises the boot path.

## Host services

Unit files and the rule live in [`deploy/`](../deploy). Install from the repo root.

**Agent firewall** (`ac-agentfw.service`, ADR-007): from the agent bridge `acbr0`, the host accepts only TCP to
the egress proxy (10.89.0.1:3128); everything else is rejected, and nothing is forwarded to or from the bridge.
Private ranges (10/8, 172.16/12, 192.168/16, 169.254/16, 100.64/10) are also dropped explicitly. A `bridge`
table drops frames switched between two agents' ports, which the `inet` hooks never see (no `br_netfilter`), so
agents cannot reach each other. It loads before containerd, has no `ExecStop` (stopping the unit leaves the rules
in place), and `reload`/`restart` replace both tables in one transaction, so reloading never duplicates rules.

firewalld filters the same packets after these rules, so it must accept the proxy port too. The `agents` zone
(`deploy/firewalld-agents.xml`) binds `acbr0` and accepts only TCP 3128. firewalld matches the interface by name,
so the binding applies when the first CNI ADD creates the bridge, with nothing to re-run. Without the zone,
`acbr0` falls into the default zone, and agents reach the proxy only if that zone happens to allow 3128
(Fedora Workstation's allows TCP 1025-65535).

```bash
sudo install -D -m 0644 deploy/agentfw.nft /etc/agent-cloud/agentfw.nft
sudo install -m 0644 deploy/ac-agentfw.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now ac-agentfw
sudo nft list table inet agentfw          # expect input: ... tcp dport 3128 accept, then reject
sudo nft list table bridge agentfw        # expect forward: meta ibrname "acbr0" ... drop
sudo install -m 0644 deploy/firewalld-agents.xml /etc/firewalld/zones/agents.xml
sudo firewall-cmd --reload && sudo firewall-cmd --zone=agents --list-all   # interfaces: acbr0, ports: 3128/tcp
```

**Egress proxy** (`ac-egress.service`, ADR-007): the agents' only way out. It allows hostnames on
`/etc/agent-cloud/egress-allow.txt` (root, 0600) on ports 443 and 80, resolves them on the host and refuses any
that resolve to a non-public address. It binds the bridge address, which exists only after the first agent's CNI
ADD creates `acbr0`, so until then it logs `10.89.0.1 not up yet` and retries every 2 s. That avoids ordering it
after an agent. The list is re-read when the file changes or on `systemctl reload ac-egress`.

```bash
cargo build --release -p ac-egress
sudo install -m 0755 target/release/ac-egress /usr/local/bin/
sudo install -m 0600 deploy/egress-allow.txt /etc/agent-cloud/egress-allow.txt
sudo install -m 0644 deploy/ac-egress.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now ac-egress
journalctl -u ac-egress -f                # one line per decision: allow|deny <agent ip> host:port [reason]
```

**Egress profiles** (ADR-016): extra hosts for some agents only, on top of the base list. A profile is
`/etc/agent-cloud/egress/profiles/<name>.txt` (root, 0600, the allowlist's format). Each agent boots with its own
proxy credential in `HTTPS_PROXY` (new on every create and resume). The gateway keeps which profiles each agent
has, and the digest of its credential, in `/etc/agent-cloud/egress/agents`, and the proxy re-reads both on
every connection. Attaching needs a token with `egress:write`, and only installed profiles can be attached.

```bash
sudo install -d -m 0700 /etc/agent-cloud/egress /etc/agent-cloud/egress/profiles
sudo install -m 0600 deploy/egress/profiles/*.txt /etc/agent-cloud/egress/profiles/
TOKEN=$(sudo cat /etc/agent-cloud/owner.token)
curl -sS -H "Authorization: Bearer $TOKEN" http://127.0.0.1:8780/api/v1/egress/profiles
# {"profiles":[{"name":"node","hosts":1},{"name":"python","hosts":2},{"name":"rust","hosts":3}]}
curl -sS -H "Authorization: Bearer $TOKEN" -X PUT --data-binary '{"profiles":["rust"]}' \
    http://127.0.0.1:8780/api/v1/agents/a1/egress
# {"id":"a1","profiles":["rust"],"effective_hosts":8}       (PUT '{"profiles":[]}' detaches all)
sudo ctr -n agents task exec --exec-id eg1 a1 sh -c \
    'curl -s -m 8 -o /dev/null -w "%{http_connect}\n" https://index.crates.io/config.json'
# 200 with rust attached, 403 without; the change applies to the next request, no restart.
journalctl -u ac-egress -f      # allow|deny <agent ip> agent=<id> host:port [reason]
```

The log's `agent=` field is the agent the credential named. It is `-` without a credential (base list only) and
`<id>?` for a refused one, which got 407. An agent booted before this change, or by `ac-ctl`, has no credential
and gets the base list: pause and resume it through the gateway. `ac-ctl doctor` checks the agents file's mode
and that every attached profile is installed.

*Gateway-only agents* (ADR-016 addendum, for untrusted Let Em Loose agents): a profile can name one MCP gateway
and drop the base list. Write it with your gateway's own name and port (another machine, not this host):

```bash
printf '!exclusive\nendpoint <gateway-host>:<port>\n' | sudo tee /etc/agent-cloud/egress/profiles/gateway.txt >/dev/null
sudo chmod 0600 /etc/agent-cloud/egress/profiles/gateway.txt
curl -sS -H "Authorization: Bearer $TOKEN" -X PUT --data-binary '{"profiles":["gateway"]}' \
    http://127.0.0.1:8780/api/v1/agents/a1/egress
# {"id":"a1","profiles":["gateway"],"effective_hosts":1}   add "rust" etc. for package mirrors
```

The proxy's unit denies private destinations as a second line of defence, so allow the gateway's address too
(its tailnet address, from `tailscale ip -4 <gateway-host>`), then restart it:

```bash
sudo systemctl edit ac-egress        # add:  [Service]  IPAddressAllow=<gateway address>/32
sudo systemctl restart ac-egress
```

The agent then reaches that host on that port only (also on the tailnet or LAN), and nothing else: not the model
API, not GitHub, not the gateway host on any other port.

*Upgrading (install order):* install the proxy first, then the profiles, then the gateway. Either order is safe.
A new proxy with an old gateway finds no agents file and gives everyone the base list. A new gateway with an old
proxy hands out credentials the old proxy ignores, so attachments do nothing until the proxy is upgraded.

```bash
cargo build --release --locked -p ac-egress -p ac-gateway -p ac-ctl
sudo install -m 0755 target/release/ac-egress /usr/local/bin/ && sudo systemctl restart ac-egress
# profiles as above, then:
sudo install -m 0755 target/release/ac-gateway target/release/ac-ctl /usr/local/bin/
sudo systemctl restart ac-gateway
```

*Rollback:* reinstall the old `ac-gateway` and restart it. Then `sudo rm /etc/agent-cloud/egress/agents`, since
an old gateway never clears digests and running agents would keep their profiles until it is gone. Then
reinstall the old `ac-egress` if wanted. Agents keep their credential in their environment until their next
resume; the old proxy ignores it.

Hosts set up before ADR-007 keep the old `cni-agents.json` (NAT on) and `resolv.conf` (public resolvers) under
`/var/lib/agent-cloud`, since both are written only once. With every agent paused, set `"ipMasq": false` and
replace `resolv.conf` with a single comment line, then resume. Pausing first matters: a CNI DEL under the new
config would leave the old masquerade rules behind. Agents pick up the image's proxy variables when they boot
again (resume or create).

**Gateway** (`ac-gateway.service`): runs as root and reads its settings from `/etc/agent-cloud/gateway.env`.
`AC_BIND` must be loopback, RFC 1918 or a tailnet address. The unit strips `AC_ALLOW_PUBLIC_BIND`, so a
public bind is refused, and `IPAddressDeny`/`IPAddressAllow` drop traffic to or from public addresses as well.

```bash
cargo build --release -p ac-gateway
sudo install -m 0755 target/release/ac-gateway /usr/local/bin/
sudo install -m 0600 deploy/gateway.env /etc/agent-cloud/gateway.env      # edit AC_BIND / AC_IMAGE
# The owner's admin token. It is printed once and only its digest is stored; keep it in a root-only
# file for the host scripts (post-reboot-check.sh and ac-job.sh read it from there).
sudo sh -c 'umask 077; ac-gateway token create owner --scopes admin > /etc/agent-cloud/owner.token'
sudo install -m 0644 deploy/ac-gateway.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now ac-gateway
TOKEN=$(sudo cat /etc/agent-cloud/owner.token)
curl -sS -H "Authorization: Bearer $TOKEN" http://127.0.0.1:8780/api/v1/agents/a1
```

**Readiness** (ADR-015): the unit is `Type=notify`, so `systemctl start|restart ac-gateway` returns once the
gateway listens, after its tokens, the startup reconcile and admission. `systemctl status ac-gateway` shows
`Status: "listening on 127.0.0.1:8780; 2 agents (0 running); reconcile done"`. A start that fails (a bad tokens
file, a bad setting, a port in use) fails the command at once, and one that hangs fails after
`TimeoutStartSec=180`. A failed reconcile is logged and the gateway serves anyway, with `reconcile failed` in its
status; `post-reboot-check.sh` FAILs on that.

*Upgrading from the `Type=simple` unit:* install the binary first, then the unit. A binary from before ADR-015
never sends READY, so under the new unit systemd would kill it after 180 s and restart it in a loop. The new
binary under the old unit gets no `NOTIFY_SOCKET` and sends nothing; until the unit is replaced, the old caveat
holds: it reports active before it listens.

```bash
cargo build --release -p ac-gateway
sudo install -m 0755 target/release/ac-gateway /usr/local/bin/
sudo systemctl restart ac-gateway                       # new binary, old unit: starts as before
sudo cp -p /etc/systemd/system/ac-gateway.service /etc/agent-cloud/ac-gateway.service.simple   # for rollback
sudo install -m 0644 deploy/ac-gateway.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl restart ac-gateway
systemctl show -p Type -p StatusText ac-gateway         # Type=notify, StatusText=listening on ...
```

Rollback (the new binary can stay; it works under either unit):

```bash
sudo install -m 0644 /etc/agent-cloud/ac-gateway.service.simple /etc/systemd/system/ac-gateway.service
sudo systemctl daemon-reload && sudo systemctl restart ac-gateway
```

**API tokens** (ADR-011): every caller gets its own token, with scopes and agents. Scopes: `agents:read`
(status, list), `agents:write` (create, pause, resume, destroy, purge), `jobs:read`, `jobs:write` (submit,
cancel), `viewer:read` (watch, history), `viewer:control` (take over, type), `egress:write`
(attach egress profiles, ADR-016), `admin` (everything). The route table is in [ADR-011](decisions.md#adr-011-scoped-api-tokens). Tokens live in `/etc/agent-cloud/tokens` (root,
0600) as digests; the commands below edit only that file, so they work while the gateway runs, which picks
the change up within a second (or at once with `sudo systemctl reload ac-gateway`).

```bash
sudo ac-gateway token create ci-a1 --scopes jobs:read,jobs:write --agents a1   # prints the token once
sudo ac-gateway token create watcher --scopes viewer:read                       # every agent (--agents '*')
sudo ac-gateway token create ci-tmp --scopes jobs:read --expires 30d            # refused (401) after 30 days
sudo ac-gateway token list          # NAME SCOPES AGENTS CREATED EXPIRES; never digests or tokens
sudo ac-gateway token revoke ci-a1
curl -sS -H "Authorization: Bearer $TOKEN" http://127.0.0.1:8780/api/v1/whoami
# {"name":"owner","scopes":["admin"],"agents":"*","expires":null}
```

A token gets 403 for a route outside its scopes and 404 for an agent outside its list (so it cannot tell which
agents exist); `GET /api/v1/agents` lists only its agents. Failures are logged with the token's name, or for an
unknown token the first 8 hex digits of its SHA-256, never the token (`journalctl -u ac-gateway | grep auth:`).
Every state-changing call is logged as `audit token=<name> action=<...> status=<code>` there and in the agent's
history. A tokens file that is unreadable, not 0600, not root's or malformed stops the gateway at startup (and
is ignored, with a log line, if it turns up later); fix it and start again.

**MCP** (ADR-017): the same token drives the gateway from an MCP client at `http://<gateway>/api/v1/mcp`
(Streamable HTTP, stateless). The client sees only the tools its token's scopes allow, and each call is checked
and audited as the REST route it names. For Claude Code:

```bash
claude mcp add --transport http agent-cloud http://127.0.0.1:8780/api/v1/mcp \
  --header "Authorization: Bearer $TOKEN"
```

*HTTPS on the tailnet* (ADR-024). Keep `AC_BIND` on loopback and let tailscaled serve it over HTTPS with the
certificate Tailscale provisions for the host's name (HTTPS certificates must be on for the tailnet, in the
admin console under DNS). The certificate puts `<host>.<tailnet>.ts.net` in the public certificate-transparency
logs for good: rename the host first if its name, or the tailnet's, should not be public.

```bash
tailscale serve status        # first: anything already served at / on 443 would be replaced
sudo tailscale serve --bg --https=443 --set-path=/ http://127.0.0.1:8780
tailscale serve status        # https://<host>.<tailnet>.ts.net (tailnet only) |-- / proxy http://127.0.0.1:8780
```

From another tailnet device use `https://<host>.<tailnet>.ts.net/` wherever this page says
`http://127.0.0.1:8780` or `http://localhost:8780` (the viewer, MCP, the API). The setting survives reboots.
Never use `tailscale funnel`, which publishes the port to the internet. `sudo tailscale serve --https=443 --set-path=/ off` turns off
this mapping only (the same flags as when it was turned on); `tailscale serve reset` would clear every
application the host serves, so keep it for a host that serves nothing else.
Then set `AC_TAILSCALE_SERVE=1` in `/etc/agent-cloud/gateway.env` and restart the gateway, so each failed
authentication is logged with the tailnet user Serve names (the gateway refuses the setting unless `AC_BIND` is
loopback).

*Hosts set up before ADR-011* used one token from `AC_TOKEN_FILE`. It was removed on 2026-11-24 (#640), and a
gateway whose `gateway.env` still sets it refuses to start and says why. To move off it:
1. `sudo sh -c 'umask 077; ac-gateway token create owner --scopes admin > /etc/agent-cloud/owner.token'`, and a
   scoped token for each other caller (a script that only runs jobs gets `jobs:read,jobs:write` for its agents).
2. Point clients at their token: the viewer page asks for it; `scripts/ac-job.sh` takes `AC_TOKEN` or reads
   `owner.token`; `scripts/post-reboot-check.sh` reads `owner.token`.
3. Remove `AC_TOKEN_FILE` from `/etc/agent-cloud/gateway.env`, `sudo systemctl restart ac-gateway`, then
   `sudo shred -u /etc/agent-cloud/gateway.token`.

**Terminal viewer** (ADR-006): served by the gateway, nothing else to install. Agents need an image with tmux
(`images/agent-shell` has it since 2026-10-20); a paused agent picks up a re-imported image when it is resumed.
How to use it:

1. From your own machine, tunnel to the gateway (it listens on loopback):
   `ssh -N -L 8780:127.0.0.1:8780 -p 30556 baileyrd@192.168.50.196` (in general:
   `ssh -N -L 8780:127.0.0.1:8780 [-p <ssh-port>] <user>@<host>`). With HTTPS on the tailnet (above), skip
   the tunnel and use `https://<host>.<tailnet>.ts.net` instead of `http://localhost:8780`.
2. Open `http://localhost:8780/ui/<agent-id>` (for example `http://localhost:8780/ui/a1`). The page asks for a
   token with `viewer:read` for that agent (or the owner's, `sudo cat /etc/agent-cloud/owner.token`), shows its
   name and scopes, and keeps it in memory only: reloading asks again. Without `viewer:control` there is no
   **Take over** button (and the gateway refuses take-over and input anyway).
3. You watch the agent's tmux session `main`, view-only. **Take over** gives you the keyboard (Ctrl+V,
   Ctrl+Shift+V and Cmd+V paste the clipboard; Ctrl+Alt+V sends a literal `^V`; the window follows your
   browser's size); **Release** hands it back. If another viewer has control you get
   **Force take over**. Closing the tab leaves the session running; the next viewer sees its scrollback.
   The bar under the header lists the session's windows (`*` marks the agent's current one; `job-*` windows
   from the task API are highlighted). Click one to watch it, and while you have control your keys go to it;
   **Follow agent** goes back to whichever window the agent has current. This is per page: the agent and other
   viewers stay where they are (no `select-window`). If the window closes the page falls back to the agent's.
4. What was shown while someone watched, with take-over and audit events: `GET /api/v1/agents/<id>/history?limit=N`
   (plain text; for example `curl -sS -H "Authorization: Bearer $TOKEN" http://127.0.0.1:8780/api/v1/agents/a1/history`).
5. A desktop agent (`images/agent-desktop`): open `/ui/desk/<agent-id>`, or **Desktop** in the terminal page's
   header. You see display `:0` at about 4 frames a second, view-only. **Take over** gives you the mouse and
   keyboard (the same lock as the terminal: one of the two pages holds it at a time); typing goes in as key
   presses, so paste by typing. Needs the image's `ffmpeg` and `xdotool` (ADR-006, desktop addendum).

**Agents page** (ADR-030, #516): `http://localhost:8780/ui/` (or the tailnet HTTPS URL with `/ui/`). It asks for a
token once, keeps it in memory only, and lists the agents that token is for, with their state and health, under a line of the host's capacity
(`GET /api/v1/capacity`: room for more agents, `/dev/shm`, guest size and job slots). With
`agents:write` it can create, pause, resume, destroy and purge them. Destroy and purge are confirmed first, and a
pause or destroy refused because the agent has a job offers to retry with `force=true`, which interrupts the job.
Without `agents:write` the page is read-only (and the gateway refuses the calls anyway). Each agent's id links
to its **agent page**, `/ui/agent/<agent-id>`: its state, its checkpoints (make one with an optional label,
delete one, and restore one once the agent is paused, which keeps the workspace it replaces as a new
checkpoint), **Egress** (its profiles and how many hosts they let it reach; with `egress:write`, tick profiles and **Save
profiles** to replace them, and the proxy applies it to the next request), and **Fork** to a new agent from the
workspace now or from a checkpoint (the token needs both agents). With `viewer:read` its header links to the
**Terminal** viewer (`/ui/<agent-id>`) and the **Desktop** stream (`/ui/desk/<agent-id>`, desktop agents only). From there **Jobs** opens its **jobs page**, `/ui/jobs/<agent-id>`: submit a prompt (with an optional timeout), the job list, and for the
job you pick its live state (long-polled), **Cancel**, and once it ends its output and witness record (ADR-029)
with the SHA-256. Job output is agent-written and is shown as plain text only. It needs `jobs:read`; submit and
cancel need `jobs:write`.

The gateway also probes each running agent every 30 s (`AC_PROBE_INTERVAL` in `gateway.env`; 0 turns it off).
A probe answering within 10 s is healthy. Failures while the host is busy are logged "slow, host busy, not acting".
Only 3 failures over 90 s on an idle host make it act. It first kills the gateway's own `ctr` clients for that
agent, then foreign ones older than the failures, each with a log line. If neither frees the agent, it reports it
as `"health":"unhealthy"` until the agent answers again (ADR-012). Every line is in the journal
(`journalctl -u ac-gateway | grep watchdog`) and in the agent's history. The thresholds are `AC_PROBE_BUDGET`,
`AC_PROBE_FAILURES`, `AC_PROBE_WINDOW`, `AC_BUSY_LOAD_PER_CORE`, `AC_BUSY_IO_SOME` and `AC_BUSY_CPU_SOME`. A
create or resume that would not fit `/dev/shm` is refused with 507 (`GET /api/v1/capacity` shows the figures;
`AC_SHM_MARGIN_MIB`, default 512). `AC_SHM_LIMIT_MIB` is for testing only and is logged as a warning. Recordings live under `/var/lib/agent-cloud/history/` (0700).

The gateway locks the data directory (`/var/lib/agent-cloud`) while it runs. `ac-ctl` against the same directory
then exits with code 3 and says so (`/var/lib/agent-cloud is in use by another process, normally ac-gateway ...:
use the gateway API at http://<AC_BIND> with a token ..., or stop ac-gateway`); it never goes through the API on
its own. Use the API with a token that has `agents:read`/`agents:write`, or stop the gateway
(`sudo systemctl stop ac-gateway`) first. Stopping the gateway leaves its agents running.

**After a host reboot** the registry still records agents as running, but containerd has no task for them.
The gateway reconciles once at startup and logs each agent it changes
(`journalctl -u ac-gateway`: `reconcile: a1 had no VM; marked paused`). It also removes what the dead VM left
behind: Kata processes and state dirs, containerd's task bundle, the netns and the CNI lease. A leftover lease
would otherwise fail the next start with `duplicate allocation is not allowed`. With the gateway stopped,
`sudo ac-ctl --image <image> --network reconcile` does the same. Then resume each agent
(`POST /api/v1/agents/<id>/resume`), which boots a fresh VM on its workspace. Verified by killing a VM's QEMU
and shim and restarting the gateway (2026-10-19), and across real reboots (2026-10-20): with a1 running at the
reboot, the gateway logged `reconcile: a1 had no VM; marked paused` and `scripts/post-reboot-check.sh` passed
(no netns, Kata processes, task or lease left; a1 resumed with its login).
Not part of agent_cloud, but easy to miss: a `claude remote-control` session used to operate the host does not
start again after a reboot. Start it by hand, or run it as a systemd user service with lingering enabled.

**Task API** (ADR-010): run a prompt in an agent as a job, with an id, live status and the result. Nothing to
install; the gateway serves it. Jobs run `claude -p` in the agent's tmux session `main`, in a window named
`job-<id>`, so you can watch one in the viewer (click it in the window list; `job-*` windows are highlighted). Settings
in `gateway.env` (restart the gateway after a change):

- `AC_JOB_PERMISSION_MODE`: `acceptEdits` (default), `auto`, `dontAsk`, `manual` or `plan`;
- `AC_JOB_ALLOWED_TOOLS`: comma-separated `claude --allowedTools` entries (default: read, search and edit files,
  `git` without push, `ls`, `cat`, `python3`, `cargo build|test|check|fmt`, `sleep`);
  a job that leaves a background task running (Chromium, say) ends 10 s after `claude` gives its result, and the
  task ends with it;
- `AC_JOB_DESKTOP_TOOLS` with `AC_JOB_DESKTOP_IMAGES` (both unset by default; set both or neither): extra
  `--allowedTools` entries, such as `Bash(chromium:*),Bash(ffmpeg:*),Bash(xdotool:*)`, for jobs of agents whose
  recorded image is one of the listed `AC_IMAGES` names (e.g. `desktop`). Other agents' jobs are unaffected;
  the gateway refuses to start on a name not in `AC_IMAGES`;
- `AC_JOB_UNSAFE=1`: `--dangerously-skip-permissions` instead. Read [security.md](security.md#task-api) first;
- `AC_JOB_MODEL_URL`: an `https://` URL (e.g. LEL's gateway, `https://<lel-gateway-host>:<port>`). Jobs that carry
  a credential reach the model there, with the credential as their token (ADR-028 addendum). Its host and port
  must be the `gateway` egress profile's `endpoint`. Unset (the default), every job uses the agent's own login.

When a queued job starts (ADR-013): its agent must have no running job, and host-wide all of these must hold.

| Setting | Default | A queued job starts only while |
|---|---|---|
| `AC_MAX_RUNNING_JOBS` | the core count (4 here) | fewer jobs than this run, on all agents together |
| `AC_JOB_CPU_PSI_MAX` | 40, recommended on every host | `/proc/pressure/cpu` some avg10 is below this (and the 1-minute load is below the core count). A safety valve against CPU saturation (3 builds reach 56–59), not a burst limiter: 20 did not hold a burst of builds at 2 ([sizing.md](sizing.md#job-start-gate-under-real-builds)). The cap and `/dev/shm` admission bound the load |
| `AC_JOB_START_SPACING` | 15 (seconds) | the newest running job started at least this long ago |

The oldest waiting job goes first, whatever its agent. A queued job's JSON says why it waits in
`queued_reason` (`agent busy`, `job slots full`, `host busy`, `start spacing`); `GET /api/v1/capacity` shows
`running_jobs`, `queued_jobs` and `max_running_jobs`; the journal logs each change of reason
(`journalctl -u ac-gateway | grep waits`). The timeout counts from the start, not the submit. The gateway logs
the limits at startup. [sizing.md](sizing.md#recommended-settings-for-this-host) relates them to measured builds.

With curl (the token goes to curl on stdin, not on its command line; it needs `jobs:read` and `jobs:write` for
the agent):

```bash
. <(sudo grep -E '^AC_BIND=' /etc/agent-cloud/gateway.env)
H() { printf 'Authorization: Bearer %s\n' "$(sudo cat /etc/agent-cloud/owner.token)"; }
J=http://$AC_BIND/api/v1/agents/a1/jobs
H | curl -sS -H @- -d '{"prompt":"reply with exactly the word pong","timeout_secs":300}' $J
# {"job_id":"6b941feec45a4c25","agent":"a1","state":"queued",...,"queued_reason":null}   202
H | curl -sS -H @- "$J/6b941feec45a4c25?wait=30"     # returns when the state changes (or after 30 s)
H | curl -sS -H @- $J/6b941feec45a4c25/output        # pong (the final message, plain text)
H | curl -sS -H @- "$J/6b941feec45a4c25/output?part=stream"   # the stream-json log
H | curl -sS -H @- -X POST $J/6b941feec45a4c25/cancel
H | curl -sS -H @- $J/6b941feec45a4c25/witness        # an ended job: record and sha256 (ADR-029)
H | curl -sSN -H @- $J/6b941feec45a4c25/events        # the job as an AG-UI run (SSE), live; ?after=N resumes
H | curl -sS -H @- $J                                # the agent's jobs, newest first
```

Or `sudo scripts/ac-job.sh a1 'reply with exactly the word pong'` (prompt `-` reads stdin; `TIMEOUT=`, `KEY=` for
an idempotency key, `STREAM=1`): it submits, waits, prints the result and exits 0 if the job succeeded. Add
`"idempotency_key":"..."` to make a retried submit return the same job. The agent must be running (409
otherwise); pause and destroy refuse an agent with a job (409) unless `?force=true`, which interrupts it. Job state
lives in `/var/lib/agent-cloud/jobs.mmap`; prompts and collected output in `/var/lib/agent-cloud/jobs/<agent>/`
(root, 0700); state changes appear in `GET .../history` as `job <id> <state>`.

**Checkpoints and forks** (ADR-018): needs the data directory on btrfs and `btrfs-progs` (`dnf install
btrfs-progs`; Fedora Workstation has it). New workspaces are then subvolumes. The gateway logs one line at
startup: `checkpoints: on`, `off` (not btrfs), or the workspaces still to migrate. Migrate each one once, with
the agent paused and the gateway stopped (`ac-ctl` needs the data directory):

```bash
sudo systemctl stop ac-gateway
sudo ac-ctl --image "$AC_IMAGE" workspace migrate a1   # a1 must be paused
sudo systemctl start ac-gateway
```

Then, with a token that has `agents:write` (and `agents:read` to list):

```bash
A=http://$AC_BIND/api/v1/agents/a1
H | curl -sS -H @- -d '{"label":"before refactor"}' $A/checkpoints   # {"id":"20261028-130512","label":...} 201
H | curl -sS -H @- $A/checkpoints                                     # {"id":"a1","max":8,"checkpoints":[...]}
H | curl -sS -H @- -X POST $A/pause
H | curl -sS -H @- -d '{"checkpoint":"20261028-130512"}' $A/restore   # {"restored":...,"kept":...}
H | curl -sS -H @- -d '{"id":"a2","checkpoint":"20261028-130512"}' $A/fork   # a2, running, 201
H | curl -sS -H @- -X DELETE $A/checkpoints/20261028-130512
```

A restore keeps the workspace it replaced as a new checkpoint (`kept`), so restoring that undoes it. Each agent
keeps at most `AC_CHECKPOINT_MAX` (default 8) checkpoints, a restore's included; at the cap, delete one first.
Checkpoints live in `/var/lib/agent-cloud/checkpoints/<agent>/` (root, 0700) and are deleted by purge. To check
the btrfs side on a new host: `sudo scripts/btrfs-checkpoint-test.sh` (a loopback btrfs, removed after). Verified
on BaileyServ (2026-10-28): with a job in a1 writing a line and a 4 KiB file each second, a checkpoint took 0.6 s
and the job kept writing; a fork from it booted in 4.8 s and read back 25 lines and 25 whole files inside its VM;
restore (0.7 s) and the restore of what it kept both read back correctly inside a1 after resume.

**Per-agent limits** (ADR-023): set in `gateway.env`, then restart the gateway. Each create and resume applies
them; a running agent gets them at its next resume.

| Setting | Limits | Applied as |
|---|---|---|
| `AC_AGENT_CPUS` | cores for the whole sandbox (QEMU, virtiofsd, the shim), such as `2` or `1.5` | `cpu.max` in `/sys/fs/cgroup/agents/kata_<id>` |
| `AC_AGENT_MEMORY_MIB` | host memory for the whole sandbox, guest RAM included; at least `default_memory` + 128 (2560 for 2048 guests) | `memory.max` in the same cgroup |
| `AC_AGENT_DISK_GIB` | data the workspace may hold, checkpointed data it wrote included | `btrfs qgroup limit` on the workspace subvolume |

CPU and memory need Kata's `sandbox_cgroup_only = true` (in `[runtime]`; set on BaileyServ). The disk limit needs
subvolume workspaces and simple quotas on their filesystem, enabled once:
`sudo btrfs quota enable --simple /var/lib/agent-cloud`. Do it before `AC_AGENT_DISK_GIB` is set (or before the
next resume): with the limit set and quotas off, every create and resume fails. Then, with the agent resumed
under the new settings, `sudo scripts/limits-test.sh <agent>` checks it (cgroup values, throttling under load, a
write refused past a temporary quota); `--enable-quota` enables quotas first when they are not on yet. In the
guest a full quota is `Disk quota exceeded`; deleting files frees nothing a checkpoint still holds.

**Backups** (ADR-021): `ac-ctl backup` writes each workspace as `btrfs send` stream files into a directory,
best on another machine. Mount it at `/mnt/agent-backups` (another path: set `AC_BACKUP_DEST` in `gateway.env`,
then `sudo systemctl edit ac-backup.service` and override `RequiresMountsFor`). The share can be any filesystem; only the workspaces need btrfs,
and they must be subvolumes (migrate plain ones first, as above). None of these commands opens the registry, so
they work while the gateway runs. For example, an NFS share on Beast exported to this host only (on Beast:
`/srv/agent-backups baileyserv(rw,sync,no_root_squash)` in `/etc/exports`; root must write it, since the streams
hold the agents' logins):

```bash
sudo mkdir -p /mnt/agent-backups
echo 'beast:/srv/agent-backups /mnt/agent-backups nfs4 _netdev,hard,noatime 0 0' | sudo tee -a /etc/fstab
sudo mount /mnt/agent-backups
sudo touch /mnt/agent-backups/.ac-backup-dest   # once, on the mounted share (see below)
sudo ac-ctl backup /mnt/agent-backups          # a1 backed up 20261028-130512 (full, 1.2 GiB)
sudo ac-ctl backup /mnt/agent-backups a1       # a1 backed up ... (incremental from 20261028-130512, 3.1 MiB)
sudo ac-ctl backups /mnt/agent-backups         # a1 20261028-130512 full / a1 ... incremental from ...
sudo install -m 0644 deploy/ac-backup.service deploy/ac-backup.timer /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now ac-backup.timer   # daily at 03:30
```

An SMB share works the same way (`cifs` in fstab, with a root-only credentials file). Each run sends against the
last backup, in full every 7th (`--full-every N`), keeps the newest 7 restorable backups per agent and the streams
they need (`--keep N`), and exits 1 if any agent was not backed up; check with `systemctl status ac-backup` or
`journalctl -u ac-backup`.

`ac-ctl backup` refuses a destination that holds neither `.ac-backup-dest` nor a completed earlier backup: that is
what an unmounted share looks like (its empty mount point, on the host disk). A destination that already
holds a completed backup (a full stream, or a state copy with its manifest) but no marker (set up before the marker existed) is marked by the next run, so upgrading
needs no step. If you pointed backups elsewhere by overriding `ExecStart` with `systemctl edit`, that
override keeps working; to let the gateway see the same path, move it into `AC_BACKUP_DEST` and drop the
override.

With `AC_BACKUP_DEST=/mnt/agent-backups` in `gateway.env` (and a gateway restart), an `admin` token for `*` can
also list the backups and start a run over the API (ADR-031). A run is the unit's, so it is the same as the timer's:

```bash
curl -sS -H "Authorization: Bearer $TOKEN" http://127.0.0.1:8780/api/v1/backups      # streams, state, last run
curl -sS -X POST -H "Authorization: Bearer $TOKEN" http://127.0.0.1:8780/api/v1/backups   # 202, or 409 while running
```

To restore, pause the agent through the gateway, then:

```bash
sudo ac-ctl restore-backup /mnt/agent-backups a1                   # the newest; or name one
# a1 restored backup 20261028-130512; the workspace it replaced is checkpoint 20261029-091502
```

Or over the API, with the agent paused and the same `admin` token (it answers when the receive is done):

```bash
curl -sS -X POST -H "Authorization: Bearer $TOKEN" -d '{"backup":"20261028-130512"}' \
  http://127.0.0.1:8780/api/v1/agents/a1/restore-backup
# {"id":"a1","restored":"20261028-130512","kept":"20261029-091502"}
```

then resume it. On a new host, or after a purge, the restore makes the workspace and `create` boots it.

A run with no agent named also copies the control-plane state to `<dest>/_state/<id>/`: the agent list the
gateway keeps in `<data>/state/agents`, the tokens file and the egress agents file, with a manifest of checksums
(ADR-021 addendum). To rebuild a lost host, install it, then before the first gateway start:

```bash
sudo ac-ctl restore-state /mnt/agent-backups                       # the newest; or name one
# restored state 20261125-033000: 2 agent(s); agents, tokens, egress-agents. Start ac-gateway: ...
sudo systemctl start ac-gateway                                    # agents that were running come back paused
sudo ac-ctl restore-backup /mnt/agent-backups a1                   # then each workspace, and resume it
```

It refuses while the gateway runs, if the registry already has agents, or if a tokens or egress file is there
with other content. To check
the btrfs side on a new host: `sudo scripts/btrfs-backup-test.sh` (loopback filesystems, removed after).

**Post-reboot check:** `sudo scripts/post-reboot-check.sh` prints PASS or FAIL per line and exits non-zero on
any FAIL. It checks that the three units are active, the `agentfw` rule counts, the `agents` zone, the
allowlist's owner and mode, and that the gateway and proxy listen only on private addresses. It checks that
every agent the gateway lists (`GET /api/v1/agents`) is paused or destroyed and has no netns, Kata processes,
containerd task or CNI lease left (destroyed agents share one PASS line; a FAIL names the agent and what is left).
Then it resumes `a1` through the gateway and, inside it, checks
`claude auth status`, `claude -p`, the API through the proxy, a denied host (example.com) and an unreachable
LAN address (192.168.50.1), and runs a job through the task API ("reply with exactly the word pong", expecting
`succeeded`). It submits that job with a throwaway token (`post-reboot-check-<pid>`, `jobs:read,jobs:write` for
`a1`): 202 for the job, 403 for pause and take-over, 404 for `a2`, then 401 once it is revoked (it is revoked on
every way out). It checks that `a1`'s PID 1 is `tini` and no zombie is left under it. It pauses `a1` again
afterwards (`KEEP_A1=1` leaves it running). It takes about 30 s.

Debugging tip: to see why a guest dies, boot it directly with `-serial file:/tmp/serial.log`
(do not pipe the console through `sudo ... | tail`; the output is lost).

## Host settings: `ac-ctl doctor` and `ac-ctl tune` (ADR-014)

`doctor` checks this host's settings against what its facts recommend, with each figure marked `measured`
(reproduces [sizing.md](sizing.md) on a host of that shape) or `extrapolated`. `tune` makes the settings it owns
match: Kata's `default_memory`, `default_vcpus` and `default_maxmemory` (notes 3 and 9 above), the `gateway.env`
keys and the `/dev/shm` fstab line. Neither opens the registry, so both work while the gateway runs.

```bash
cargo build --release -p ac-ctl && sudo install -m 0755 target/release/ac-ctl /usr/local/bin/
ac-ctl doctor                        # as a user: gateway.env and the firewall are skipped, and it says so
sudo ac-ctl doctor --profile build   # everything; exit 0 all ok, 1 warnings, 4 errors
sudo ac-ctl doctor --json | python3 -m json.tool
ac-ctl doctor --explain              # every rule, its evidence and its manual fix
ac-ctl doctor --facts-file deploy/hosts/32g-8core-nvme.json --profile build   # plan a host you do not have
sudo ac-ctl tune                     # dry run: the diffs it would make, then any manual steps
sudo ac-ctl tune --apply             # with every Kata VM paused; then doctor again
sudo ac-ctl tune --apply --restart-gateway   # also restart the gateway and wait for its port
```

- *Profiles.* `idle`, `build` (default) or `heavy` choose `default_memory`. `tune --profile heavy --apply` also
  writes `AC_PROFILE=heavy` to `gateway.env`, which doctor and the gateway then judge against.
- *Backups.* Every file `--apply` changes is first copied to `<file>.ac-tune-<UTC stamp>`, for example
  `/etc/kata-containers/configuration.toml.ac-tune-20261023T150102Z`. To undo, copy it back.
- *What it will not do.* Reboot, remount (it prints `sudo mount -o remount,size=<N>M /dev/shm`), rebuild the
  initrd (`sudo scripts/fix-kata-initrd.sh`) or touch the firewall and units: it prints those as manual steps.
  It refuses while a Kata VM runs (`--force` overrides; the agents it names keep the old settings until paused
  and resumed) and refuses a `/dev/shm` smaller than what is in use.
- *Trying it on copies.* `--root DIR` reads and edits `DIR/etc/fstab`, `DIR/etc/kata-containers/configuration.toml`
  and `DIR/etc/agent-cloud/gateway.env` instead (no root needed); the other facts are still this host's:
  ```bash
  R=$(mktemp -d); mkdir -p $R/etc/kata-containers $R/etc/agent-cloud
  cp /etc/fstab $R/etc/; cp /etc/kata-containers/configuration.toml $R/etc/kata-containers/
  sudo cat /etc/agent-cloud/gateway.env > $R/etc/agent-cloud/gateway.env
  ac-ctl tune --root $R && ac-ctl tune --root $R --apply && ac-ctl tune --root $R
  ```
- *Facts files.* `sudo ac-ctl doctor --json` includes `facts`; save them (or write a subset by hand: only
  `mem_total_mib` and `cores` are required) and pass the file to `--facts-file`. `deploy/hosts/` has this host
  and a hypothetical 32 GiB / 8 core / NVMe box.
- *The gateway* logs one line at startup when its settings differ from the recommendation
  (`journalctl -u ac-gateway | grep 'settings differ'`); it never changes them.
- `scripts/post-reboot-check.sh` runs `ac-ctl doctor --json`: errors FAIL, warnings PASS with their count.

## Operations: commands not to run

- **No prune against the agent image store without listing first.** `ctr content prune`, `ctr images prune`,
  `podman system prune` and `podman image prune` delete whatever they consider unreferenced, and that has
  included images in use: one run deleted the layers of `localhost/agent-shell:dev` and `nginx:alpine`, and both
  had to be re-imported at their original digests. Before any of them, list what is there and what it would
  delete (`sudo ctr -n agents images ls`, `sudo ctr -n agents content ls`, `podman images -a`) and compare
  digests afterwards. To restore an image from podman: `podman save localhost/agent-shell:dev | sudo ctr -n
  agents images import -`, then check the digest in `sudo ctr -n agents images ls` against the one noted before.
- **Never give a live `ctr task exec` EOF on stdin**: no pipe, no file, not `< /dev/null`. It wedges the Kata
  shim for that agent ([Fedora note 8](#fedora-44-notes-verified-on-baileyserv-i5-3550-2026-10-18), ADR-006,
  ADR-010); hold stdin open from a FIFO instead. The watchdog recovers a wedge in about 2 minutes (ADR-012), but
  do not cause one.
- **No `dnf install` after the proxy `ENV` lines in `images/agent-shell/Containerfile`.** From that point every
  build step goes through `HTTPS_PROXY=http://10.89.0.1:3128`, which allows only the model API, so the mirrors
  are refused and the step fails. Put packages in the `dnf install` above the `ENV` lines, or, for a step that
  must come later, pass the proxy settings as build-time `--build-arg` values instead.
