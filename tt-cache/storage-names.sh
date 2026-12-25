# shellcheck shell=bash
# Source me, after old-names.sh. The settings that are the same for every storage, turned into the ones of each provider that the rest of the
# scripts read. crates/tt-cache/src/storage_names.rs does the same for the cache service: change both.
#   TT_CACHE_STORAGE_URL                              https://<host>/<bucket or container>. Azure Blob or S3 follows from the host; TT_CACHE_BACKEND wins
#   TT_CACHE_STORAGE_KEY_ID, _KEY_SECRET              the key that may write. Azure has no key ID: the secret is the SAS
#   TT_CACHE_STORAGE_READ_KEY_ID, _READ_KEY_SECRET    the key that may only read
#   TT_CACHE_STORAGE_REGION                           for a server that needs one
# Nothing is exported: a credential gets no second name in the environment of a build.
_tt_storage_names() {
  local url=${TT_CACHE_STORAGE_URL:-} host bucket= endpoint= id=${TT_CACHE_STORAGE_KEY_ID:-} secret=${TT_CACHE_STORAGE_KEY_SECRET:-}
  local rid=${TT_CACHE_STORAGE_READ_KEY_ID:-} rsecret=${TT_CACHE_STORAGE_READ_KEY_SECRET:-} rw=rw nl=$'\n'
  url=${url//[$'\r\n\t ']/}; url=${url%/}
  [ -n "$url" ] || return 0
  if [[ $url =~ ^(https?://[^/]+.*)/([^/]+)$ ]]; then endpoint=${BASH_REMATCH[1]} bucket=${BASH_REMATCH[2]}; else endpoint=$url; fi
  host=${endpoint#*://}; host=${host%%/*}
  if [ -z "${TT_CACHE_BACKEND:-}" ]; then case $host in *.blob.core.windows.net) TT_CACHE_BACKEND=azure ;; *) TT_CACHE_BACKEND=s3 ;; esac; fi
  # one value per name, on one line: the S3 form below has a setting per line
  id=${id//[$'\r\n\t ']/} secret=${secret//[$'\r\n\t ']/} rid=${rid//[$'\r\n\t ']/} rsecret=${rsecret//[$'\r\n\t ']/}
  [ -n "$secret" ] || { id=$rid secret=$rsecret rw=ro; }        # a reader has only the read key
  case $TT_CACHE_BACKEND in
    azure)
      TT_CACHE_AZURE_BLOB_ENDPOINT=$endpoint TT_CACHE_AZURE_CONTAINER=$bucket
      [ -z "$secret" ] || TT_CACHE_AZURE_SAS=$secret
      [ -z "$rsecret" ] || TT_CACHE_SAS_RO=$rsecret ;;
    s3)
      TT_CACHE_S3_ENDPOINT=$endpoint TT_CACHE_S3_BUCKET=$bucket
      [ -z "${TT_CACHE_STORAGE_REGION:-}" ] || TT_CACHE_S3_REGION=$TT_CACHE_STORAGE_REGION
      [ -z "$secret" ] || TT_CACHE_S3_CREDENTIALS="AWS_ACCESS_KEY_ID=$id${nl}AWS_SECRET_ACCESS_KEY=$secret${nl}TT_CACHE_S3_ACCESS=$rw"
      [ -z "$rsecret" ] || TT_CACHE_S3_CREDENTIALS_RO="AWS_ACCESS_KEY_ID=$rid${nl}AWS_SECRET_ACCESS_KEY=$rsecret${nl}TT_CACHE_S3_ACCESS=ro" ;;
  esac
}
case $- in *x*) set +x; _tt_storage_names; set -x ;; *) _tt_storage_names ;; esac       # a value can be a credential: never traced
unset -f _tt_storage_names
