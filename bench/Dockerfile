# BuildKit's own Dockerfile syntax, so that nothing extra is pulled.
# base: every toolchain, no package. project: base + one checkout + what its setup installs. tt: project + tt-cache and its generated files.
FROM rust:1-slim@sha256:ad7ede69a91f2774ba938f9beeb7971568f056854f269b7be7b27cfb4d72062e AS rust
FROM node:24-slim@sha256:57701ab7c5e907b8a28c043c4ae5dad66156fc2016bc05602f07d688cf2c0202 AS node
FROM mcr.microsoft.com/dotnet/sdk:10.0@sha256:20ea3ff66cb468380b277c332b64cf816a385e44179a11f43fbd9385de4b0f60 AS dotnet10

FROM mcr.microsoft.com/dotnet/sdk:11.0@sha256:d50f6bd1a60bcc7a16eb0ea542e5663a7ddba5308a35f106c53e5c4465873831 AS base
# certificates of a TLS-inspecting proxy, if the runner was given any (--ca)
COPY certs/ /usr/local/share/ca-certificates/bench/
RUN apt-get update -qq \
  && apt-get install -y -qq --no-install-recommends build-essential ca-certificates cmake git libssl-dev pkg-config python3 python3-venv unzip xz-utils > /dev/null \
  && rm -rf /var/lib/apt/lists/* && update-ca-certificates > /dev/null \
  && useradd --create-home --uid 1001 --shell /bin/bash bench
COPY --from=dotnet10 /usr/share/dotnet /usr/share/dotnet
COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules /usr/local/lib/node_modules
COPY --from=rust --chown=bench /usr/local/rustup /usr/local/rustup
COPY --from=rust /usr/local/cargo/bin /usr/local/cargo/bin
ENV RUSTUP_HOME=/usr/local/rustup PATH=/usr/local/cargo/bin:/home/bench/.local/bin:$PATH NODE_USE_SYSTEM_CA=1 SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt \
    DOTNET_NOLOGO=1 DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_GENERATE_ASPNET_CERTIFICATE=false DO_NOT_TRACK=1 NX_NO_CLOUD=true PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 NUGET_CERT_REVOCATION_MODE=offline LANG=C.UTF-8 COREPACK_ENABLE_DOWNLOAD_PROMPT=0
RUN ln -s ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm && ln -s ../lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx \
  && npm install --global --silent --no-fund --no-audit pnpm@12.31.0 \
  && python3 -m venv /opt/uv && /opt/uv/bin/pip install --quiet uv==0.14.0 && ln -s /opt/uv/bin/uv /opt/uv/bin/uvx /usr/local/bin/ \
  && rm -rf /root/.npm /root/.cache /tmp/*
USER bench
RUN git config --global user.name bench && git config --global user.email bench@localhost && git config --global advice.detachedHead false && dotnet help > /dev/null
WORKDIR /src

# tt-cache from the source of one commit, laid out as in the install package (tt-dotnet/packaging)
FROM base AS ttbuild
COPY --chown=bench tt-cache/ /home/bench/tt/
RUN cd ~/tt && cargo build --quiet --release --locked --manifest-path crates/Cargo.toml \
  && mkdir -p libexec "tt-dotnet/prebuilt/$(uname -m)-linux" && cp crates/target/release/tt-cache libexec/ \
  && bin/tt-cache dotnet build-library "tt-dotnet/prebuilt/$(uname -m)-linux" \
  && (mkdir /tmp/sdk10 && cd /tmp/sdk10 && echo '{"sdk":{"version":"10.0.100","rollForward":"latestFeature"}}' > global.json && TT_CACHE_HOME=$HOME/tt ~/tt/bin/tt-cache dotnet bundle-task) \
  && tt-cache/install-turbo.sh && TT_CACHE_TOOLS_DIR=$HOME/tt/sccache-bin tt-cache/install-sccache.sh \
  && rm -rf crates tt-dotnet/native/target spikes fixtures

FROM base AS project
ARG APT= SETUP=true COMMITS=0
USER root
RUN [ -z "$APT" ] || { apt-get update -qq && apt-get install -y -qq --no-install-recommends $APT > /dev/null && rm -rf /var/lib/apt/lists/*; }
# .NET without NuGet's check for vulnerable packages: an advisory that comes out later would break the build of an older commit (NU1903)
# In Microsoft.Common.props: with an own file next to Microsoft.Common.targets, tt-cache does not know how a project is compiled, and caches no compile
RUN for sdk in /usr/share/dotnet/sdk/*/; do d="$sdk/Current/Imports/Microsoft.Common.props/ImportBefore"; mkdir -p "$d" \
  && echo '<Project><PropertyGroup><NuGetAudit>false</NuGetAudit></PropertyGroup></Project>' > "$d/tt-bench.props"; done
USER bench
COPY --chown=bench src/ /src/
COPY container/ /opt/bench/
# the builds start before the project's last COMMITS commits: those come later, one by one
RUN git tag bench-pin && git checkout -q --detach "bench-pin~$COMMITS" && bash -euo pipefail -c "$SETUP" && /opt/bench/forget.sh

FROM project AS tt
ARG ADOPT=true SETUP=true COMMITS=0
COPY --from=ttbuild /home/bench/tt /opt/tt-cache
ENV TT_CACHE_TOOLS_DIR=/opt/tt-cache/sccache-bin
COPY --chown=bench turboturbo.toml /opt/bench-turboturbo.toml
RUN /opt/bench/adopt.sh && /opt/bench/forget.sh
