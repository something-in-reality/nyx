# Writes the environment of a builder to its first output, and creates the others. The parts are separated by lines with
# a zero byte: the variables, the functions, and the two files with structured attributes, if there are any.
set -e
if [ -e "${NIX_ATTRS_SH_FILE-}" ]; then . "$NIX_ATTRS_SH_FILE"; fi
export IN_NIX_SHELL=impure
export dontAddDisableDepTrack=1
if [ -n "${stdenv-}" ]; then . "$stdenv/setup"; fi

nyx_dump() {
    declare -p
    printf '\0\n'
    unset -f nyx_dump
    declare -f
    if [ -e "${NIX_ATTRS_SH_FILE-}" ]; then
        printf '\0\n%s\0\n%s' "$(<"$NIX_ATTRS_SH_FILE")" "$(<"$NIX_ATTRS_JSON_FILE")"
    fi
}

if [ -e "${NIX_ATTRS_SH_FILE-}" ]; then
    nyx_outputs=("${outputs[@]}")
else
    nyx_outputs=()
    for nyx_name in $outputs; do nyx_outputs+=("${!nyx_name}"); done
fi
nyx_dump > "${nyx_outputs[0]}"
for nyx_name in "${nyx_outputs[@]:1}"; do : > "$nyx_name"; done
