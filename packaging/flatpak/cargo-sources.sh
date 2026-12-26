#!/bin/sh
# Writes packaging/flatpak/cargo-sources.json from Cargo.lock, for flatpak-builder's offline
# cargo build. Run from the repository root; needs python3 (with venv) and network.
set -eu
GENERATOR_REV=41c20aa10819cdb2a4f3ca171758a96d1955c018
GENERATOR_SHA256=0a2db6be87d75910facef28ab46d4d6460802e8419ab850d0caa6a364d26b380
venv="${TMPDIR:-/tmp}/flatpak-cargo-generator"
python3 -m venv "$venv"
"$venv/bin/pip" install --quiet aiohttp==3.14.5 tomlkit==0.15.1
curl -fsSL "https://raw.githubusercontent.com/flatpak/flatpak-builder-tools/$GENERATOR_REV/cargo/flatpak-cargo-generator.py" -o "$venv/generator.py"
echo "$GENERATOR_SHA256  $venv/generator.py" | sha256sum -c -
"$venv/bin/python" "$venv/generator.py" Cargo.lock -o packaging/flatpak/cargo-sources.json
