#!/usr/bin/env bash
# Load the `docker save` archives of a caller in another repository. Each image
# tag in an archive must be one of the image inputs given as arguments, so an
# archive cannot replace an upstream runtime image. An input cannot name an
# image of the Kurtosis arguments template. Empty arguments are ignored.
set -euo pipefail
directory="${1:?archive directory}"
shift
template="${EEZ_KURTOSIS_ARGS_TEMPLATE:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)/testing/kurtosis/ci-args.yaml}"

# docker records an image without a registry under docker.io and an image
# without a tag as :latest.
normalize() {
    local image="$1"
    [[ "${image##*/}" == *[:@]* ]] || image="$image:latest"
    image="${image#docker.io/}"
    printf '%s\n' "${image#library/}"
}

reserved=" "
while IFS= read -r image; do
    reserved+="$(normalize "$image") "
done < <(sed -nE 's/^[[:space:]]*[a-z_]*image:[[:space:]]*([^[:space:]#]+).*/\1/p' "$template")

allowed=" "
for image in "$@"; do
    [[ -n "$image" ]] || continue
    image="$(normalize "$image")"
    [[ "$reserved" != *" $image "* ]] || {
        echo "$image is an image of the Kurtosis network and cannot come from a caller archive" >&2
        exit 1
    }
    allowed+="$image "
done

check_tag() { # <archive> <tag>
    [[ "$allowed" == *" $(normalize "$2") "* ]] || {
        echo "$1 contains $2, which is not an image input of the caller" >&2
        exit 1
    }
}

archives=()
for archive in "$directory"/*.tar; do
    [[ -f "$archive" ]] && archives+=("$archive")
done
(( ${#archives[@]} > 0 )) || { echo "no image archive in $directory" >&2; exit 1; }

# Check every archive before loading any. docker reads manifest keys without
# regard to case, so a key that only differs in case is rejected.
for archive in "${archives[@]}"; do
    manifest="$(tar -xOf "$archive" manifest.json)" || { echo "$archive has no manifest.json" >&2; exit 1; }
    jq -e 'type == "array" and length > 0 and all(.[];
            type == "object" and all(keys[]; ascii_downcase != "repotags" or . == "RepoTags")
            and (.RepoTags | type == "array" and length > 0))' <<<"$manifest" >/dev/null \
        || { echo "$archive must have a tag for each image in manifest.json" >&2; exit 1; }
    while IFS= read -r tag; do
        check_tag "$archive" "$tag"
    done < <(jq -r '.[].RepoTags[]' <<<"$manifest")
done

# Check what docker loaded, too: it is the reader that counts.
for archive in "${archives[@]}"; do
    output="$(docker load --input "$archive")"
    printf '%s\n' "$output"
    # The containerd image store also prints "Loaded image ID:" for a tagged
    # image, so only the tagged lines count.
    loaded=0
    while IFS= read -r line; do
        case "$line" in
            "Loaded image: "*) check_tag "$archive" "${line#Loaded image: }"; loaded=$((loaded + 1)) ;;
        esac
    done <<<"$output"
    (( loaded > 0 )) || { echo "docker loaded no tagged image from $archive" >&2; exit 1; }
done
