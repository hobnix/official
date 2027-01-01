#!/bin/sh
# Runs once as root in the build VM (`hs ext agents image`): what a task VM holds (ADR 0055 V1, ADR 0053 R7). Nothing of a repository
# takes part. @PROXY@ is filled in by the program.
exec > /var/log/agents-image.log 2>&1
set -eux
export DEBIAN_FRONTEND=noninteractive

CLAUDE_VERSION=2.1.358
CLAUDE_SHA512=849ceaecafa85b02d901ee95969080be4d961376502b26f34af7811376bef550f920240792873e279c2ed5a89a6c9b9369f308987112f62f4241823a2df17528
RUST=1.94.1

cloud-init status --wait || true
apt-get update
# what the tests and builds of hobnix/core and hobnix/official call
apt-get install -y --no-install-recommends \
    ca-certificates curl git bash jq attr psmisc python3 python3-pil python3-venv shellcheck shfmt \
    build-essential pkg-config musl-tools libsqlite3-dev nodejs npm rustup nix-bin nix-setup-systemd

if ! id agent >/dev/null 2>&1; then
    # the cloud image comes with a default user that holds UID 1000, which the program gives to a task
    if holder=$(id -nu 1000 2>/dev/null); then userdel -r "$holder"; fi
    useradd --uid 1000 --user-group --create-home --shell /bin/bash agent
fi
usermod -aG nix-users agent
su agent -c "rustup toolchain install $RUST --profile minimal -c clippy -c rustfmt -t x86_64-unknown-linux-musl && rustup default $RUST"

# Claude Code, one pinned version, checked before it is unpacked
cd /tmp
curl -sSfL -o claude.tgz "https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/-/claude-code-linux-x64-$CLAUDE_VERSION.tgz"
echo "$CLAUDE_SHA512  claude.tgz" | sha512sum -c -
tar -xzf claude.tgz package/claude
install -m 0755 package/claude /usr/local/bin/claude
rm -rf claude.tgz package
claude --version

# a task commits: without a name git refuses
git config --system user.name "Hobnix Agent"
git config --system user.email "agent@localhost"

# the sign-in (ADR 0053 R1): the person runs this, Claude Code does the rest
cat > /usr/local/bin/agents-login <<'LOGIN'
#!/bin/sh
export HOME=/home/agent CLAUDE_CONFIG_DIR=/var/lib/claude DISABLE_AUTOUPDATER=1 CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1
export HTTPS_PROXY=@PROXY@ HTTP_PROXY=@PROXY@
exec claude auth login
LOGIN
chmod 0755 /usr/local/bin/agents-login

apt-get clean
# a VM made from the image gets its own identity and grows its disk
cloud-init clean --logs
: > /etc/machine-id
sync
