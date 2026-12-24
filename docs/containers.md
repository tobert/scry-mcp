# Running scry in a container

scry's own sandbox prevents mistakes, not attacks. A container is a real
boundary, so inside one you can turn the sandbox off and let models use Python
freely: any import, `open()`, subprocesses, `pip install`. The `Containerfile`
builds an image with scry, Python 3.14 and the packages the `plot` and `science`
loadouts need.

These instructions use rootless [Podman](https://podman.io) on Linux with cgroup
v2. They were tested with Podman 6.1; older versions may not know every Quadlet
key. They have not been tested with SELinux enforcing, where the two host mounts
need `:z`.

## Build

```sh
podman build -t scry-mcp .
```

Add tools your models would like with build arguments:

```sh
podman build -t scry-mcp \
  --build-arg APT_EXTRA="ffmpeg git graphviz fonts-noto-cjk" \
  --build-arg PIP_EXTRA="pillow seaborn" .
```

`PYTHON` and `RUST` choose the base image versions. Package versions aren't
pinned, so a rebuild picks up new releases.

## One client, over stdio

```sh
claude mcp add -s user scry -- podman run --rm -i --network=none scry-mcp stdio --no-sandbox
```

Nothing is kept when the client disconnects. Drop `--network=none` if cells
should reach the network.

## Shared, as a systemd user service

[`contrib/podman/scry-mcp.container`](../contrib/podman/scry-mcp.container) is a
Quadlet, which Podman turns into `scry-mcp.service`:

```sh
mkdir -p ~/.config/containers/systemd
cp contrib/podman/scry-mcp.container ~/.config/containers/systemd/
systemctl --user daemon-reload
systemctl --user start scry-mcp
journalctl --user -u scry-mcp -f
```

It also starts at login, or at boot after `loginctl enable-linger`; a Quadlet
needs no `systemctl enable`. If you used
[the plain service](serving.md#running-as-a-systemd-user-service), disable it and
remove its unit file and drop-ins first, because it has the same name.

Clients connect to `$XDG_RUNTIME_DIR/scry/mcp.sock` as they would without a
container. The socket and the archive have the same paths inside and out, so
the file names in tool results open on the host. The gallery is at
<http://localhost:3333/gallery/>.

Change settings in a drop-in,
`~/.config/containers/systemd/scry-mcp.container.d/local.conf`. An empty `Exec=`
isn't needed; the last one wins:

```ini
[Container]
Exec=serve --no-sandbox --gallery tcp:0.0.0.0:3333 --gallery-url https://box.tailnet-1234.ts.net:8443/
```

To update, rebuild the image and run `systemctl --user restart scry-mcp`. Python
state is lost; boards and cell logs are kept.

## What a cell can reach

With the Quadlet as shipped:

| | |
|---|---|
| Your home directory and other host files | No. Only the mounts below are visible |
| All of `~/.local/state/scry` and `$XDG_RUNTIME_DIR/scry` | **Yes, read and write.** Any cell can alter or delete archived boards, including those of another scry that keeps its files there |
| `/home/scry` | Yes. A volume (`scry-home`) that survives restarts |
| Rest of the container | Read-only, except `/tmp`, `/var/tmp` and `/dev/shm`, which are emptied on restart |
| Internet, LAN, tailnet | **Yes** |
| Services bound only to the host's loopback (`127.0.0.1`) | No, with Podman's default `pasta` network. Check yours if you depend on it |
| Services on the host's other addresses | **Yes**, like any machine on your network |
| Memory, and processes plus threads | At most 4 GB and 4096 |
| Disk | **No limit.** The archive and home volume are on your disk, and scry never prunes the archive |

A service on your network that trusts anyone who can connect also trusts these
cells. `Network=none` cuts all of it, along with `pip install` and the gallery.

`UserNS=keep-id` is what lets clients in: scry accepts connections only from its
own uid, and this makes the container's user the same uid as yours. The process
runs without capabilities.

Notebooks aren't isolated from each other. They run as one user, and every client
shares them. To keep groups of agents apart, run a second container with its own
socket directory, archive and home volume.
