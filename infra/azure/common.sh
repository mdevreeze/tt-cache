# shared config for infra scripts (sourced)
. "$(dirname "${BASH_SOURCE[0]}")/../../tt-cache/old-names.sh"
: "${TT_CACHE_CONTAINER:=cache}"
