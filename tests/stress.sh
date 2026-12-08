#!/bin/sh
# Audit helper: siege stress test + a few curl sanity checks.
# Start the server first:  cargo run --release -- config/server.conf
# NOTE: siege is a stress tool. Only run it against your own server.
URL=${1:-http://127.0.0.1:8080/}

echo "== siege -b (availability must be >= 99.5%) =="
siege -b -t30S "$URL"

echo "== curl sanity checks =="
curl -si "$URL" | head -1
curl -s -o /dev/null -w "404 page      -> %{http_code}\n" "${URL}does-not-exist"
curl -s -o /dev/null -w "403 traversal -> %{http_code}\n" --path-as-is "${URL}../Cargo.toml"
curl -s -o /dev/null -w "405 POST /    -> %{http_code}\n" -X POST "$URL"
curl -s -o /dev/null -w "redirect      -> %{http_code} %{redirect_url}\n" "${URL}old-page"
curl -s -o /dev/null -w "cgi           -> %{http_code}\n" "${URL}cgi-bin/hello.py?name=audit"
printf 'hello upload' > /tmp/localhost_upload.txt
curl -s -o /dev/null -w "upload        -> %{http_code}\n" -F file=@/tmp/localhost_upload.txt "${URL}uploads"
curl -s -o /dev/null -w "delete        -> %{http_code}\n" -X DELETE "${URL}uploads/localhost_upload.txt"
curl -s -o /dev/null -w "chunked POST  -> %{http_code}\n" -H 'Transfer-Encoding: chunked' -d 'chunked body' "${URL}uploads/chunked.txt"
curl -s -o /dev/null -X DELETE "${URL}uploads/chunked.txt"
