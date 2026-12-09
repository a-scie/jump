#!/usr/bin/env bash

set -euo pipefail

if (( $# != 1 )); then
  echo "Usage: $0 <bind base dir>"
  exit 1
fi
BIND_BASE_DIR="$1"

# N.B.: Embedded quotes here force JSON escape processing in Rust deserialization code which
# requires a String allocation stressing: https://github.com/a-scie/jump/issues/460
if [ "${OS}" = "windows" ]; then
  BOUND_DIR_PATH="$(cygpath -w "${BIND_BASE_DIR}/dir" | sed -e 's|\\|\\\\|g')"
  BOUND_DIR_JSON_ENCODED="${BOUND_DIR_PATH}"
else
  BOUND_DIR_PATH="${BIND_BASE_DIR}/\"dir\""
  BOUND_DIR_JSON_ENCODED="${BIND_BASE_DIR}/\\\"dir\\\""
fi

BOUND_FILE="${BIND_BASE_DIR}/file"
BOUND_EXISTS="${BIND_BASE_DIR}/exists"

mkdir -p "${BOUND_DIR_PATH}"
echo "file" > "${BOUND_FILE}"
echo "exists" > "${BOUND_EXISTS}"

if [ "${BIND_JSON:-0}" = "1" ]; then
  cat << EOF > "${SCIE_BINDING_JSON}"
[
  {"key": "BOUND_DIR", "value": "${BOUND_DIR_JSON_ENCODED}", "brake": "exists"},
  {"key": "BOUND_FILE", "value": "${BOUND_FILE}", "brake": "exists"},
  {"key": "BOUND_EXISTS", "value": "${BOUND_EXISTS}"}
]
EOF
else
  cat << EOF > "${SCIE_BINDING_ENV}"
BOUND_DIR=${BOUND_DIR_PATH}
BOUND_FILE=${BOUND_FILE}
BOUND_EXISTS=${BOUND_EXISTS}
EOF
fi