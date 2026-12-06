#!/usr/bin/env bash
# Load the `docker save` archives of a caller in another repository. Each image
# tag in an archive must be one of the image inputs given as arguments, so an
# archive cannot replace an upstream runtime image. Empty arguments are ignored.
set -euo pipefail
directory="${1:?archive directory}"
shift

allowed=" "
for image in "$@"; do
    [[ -n "$image" ]] || continue
    # docker save records an image without a tag as :latest.
    [[ "${image##*/}" == *[:@]* ]] || image="$image:latest"
    allowed+="$image "
done

archives=()
for archive in "$directory"/*.tar; do
    [[ -f "$archive" ]] && archives+=("$archive")
done
(( ${#archives[@]} > 0 )) || { echo "no image archive in $directory" >&2; exit 1; }

for archive in "${archives[@]}"; do
    tags="$(tar -xOf "$archive" manifest.json | jq -er '.[].RepoTags // [] | .[]')" \
        || { echo "$archive has no tagged image in manifest.json" >&2; exit 1; }
    while IFS= read -r tag; do
        [[ "$allowed" == *" $tag "* ]] || {
            echo "$archive contains $tag, which is not an image input of the caller" >&2
            exit 1
        }
    done <<<"$tags"
done
for archive in "${archives[@]}"; do
    docker load --input "$archive"
done
