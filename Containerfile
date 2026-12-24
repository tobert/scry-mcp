# scry-mcp in a container: the container is what contains the Python, so scry's
# own advisory sandbox is off inside it. See docs/containers.md.
#
#   podman build -t scry-mcp .
#   podman run --rm -i --network=none scry-mcp stdio --no-sandbox
#
# Extra packages for cells to use:
#   podman build -t scry-mcp --build-arg APT_EXTRA="ffmpeg git" --build-arg PIP_EXTRA="pillow" .

ARG PYTHON=3.14
ARG RUST=1

FROM docker.io/library/rust:${RUST}-slim-trixie AS rust

# Built against the same Python that runs it: the binary links libpython.
FROM docker.io/library/python:${PYTHON}-slim-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends gcc libc6-dev \
    && rm -rf /var/lib/apt/lists/*
COPY --from=rust /usr/local/rustup /usr/local/rustup
COPY --from=rust /usr/local/cargo /usr/local/cargo
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH
WORKDIR /src
COPY . .
RUN cargo build --release --locked --bin scry-mcp

FROM docker.io/library/python:${PYTHON}-slim-trixie
ARG APT_EXTRA=""
ARG PIP_EXTRA=""
RUN if [ -n "$APT_EXTRA" ]; then \
        apt-get update && apt-get install -y --no-install-recommends $APT_EXTRA \
        && rm -rf /var/lib/apt/lists/*; \
    fi
# What the plot and science loadouts preload, then yours.
RUN pip install --no-cache-dir --root-user-action=ignore \
    numpy matplotlib scipy sympy networkx pandas $PIP_EXTRA
COPY --from=build /src/target/release/scry-mcp /usr/local/bin/scry-mcp
COPY LICENSE /usr/share/doc/scry-mcp/LICENSE
# The binary embeds these fonts.
COPY fonts/LICENSE /usr/share/doc/scry-mcp/LICENSE.fonts

RUN useradd --uid 1000 --create-home scry \
    && install -d -o scry -g scry -m 0700 /run/scry /state /state/scry
# serve's defaults: MCP on /run/scry/mcp.sock, the archive under /state/scry.
ENV XDG_RUNTIME_DIR=/run XDG_STATE_HOME=/state PIP_USER=1 PATH=/home/scry/.local/bin:$PATH
USER scry
WORKDIR /home/scry
ENTRYPOINT ["scry-mcp"]
CMD ["serve", "--no-sandbox"]
