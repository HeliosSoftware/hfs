#!/usr/bin/env bash
# Write sitemap.xml for the built mdBook site, for search engines.
#
# Usage: book-sitemap.sh <built book dir> <site base URL>
#   e.g. book-sitemap.sh book/book https://heliossoftware.github.io/hfs/
#
# Lists every HTML page of the book except 404.html and pages that carry a
# robots "noindex" meta tag (mdBook marks print.html and toc.html that way).
# index.html is listed as the base URL itself. Run it right after
# `mdbook build`, before anything else is copied into the output directory, so
# that only book pages end up in the sitemap.
set -euo pipefail

dir=${1:?usage: book-sitemap.sh <built book dir> <site base URL>}
base=${2:?usage: book-sitemap.sh <built book dir> <site base URL>}
base=${base%/}/

if [[ ! -f "$dir/index.html" ]]; then
  echo "book-sitemap: $dir/index.html not found; run mdbook build first" >&2
  exit 1
fi

xml_escape() {
  local s=$1
  s=${s//&/&amp;}
  s=${s//</&lt;}
  s=${s//>/&gt;}
  printf '%s' "$s"
}

count=0
{
  echo '<?xml version="1.0" encoding="UTF-8"?>'
  echo '<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">'
  while IFS= read -r page; do
    rel=${page#"$dir"/}
    [[ $rel == 404.html ]] && continue
    grep -qiE '<meta name="robots" content="[^"]*noindex' "$page" && continue
    if [[ $rel == index.html ]]; then
      url=$base
    else
      url=$base$rel
    fi
    printf '  <url><loc>%s</loc></url>\n' "$(xml_escape "$url")"
    count=$((count + 1))
  done < <(find "$dir" -name '*.html' -type f | LC_ALL=C sort)
  echo '</urlset>'
} > "$dir/sitemap.xml.tmp"

mv "$dir/sitemap.xml.tmp" "$dir/sitemap.xml"
echo "book-sitemap: wrote $count URLs to $dir/sitemap.xml"
