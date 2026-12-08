#!/bin/sh
# Shell CGI: the body arrives on stdin (EOF = end), request data in environment variables.
BODY=$(cat)
printf 'Content-Type: text/plain\r\n\r\n'
printf 'Hello from sh!\nmethod=%s\nquery=%s\nbody=%s\n' "$REQUEST_METHOD" "$QUERY_STRING" "$BODY"
