#!/usr/bin/env python3
import html
import os
import sys
from urllib.parse import parse_qs

# The server runs this script with its own directory as cwd, passes the script
# path as argv[1], and sets PATH_INFO / QUERY_STRING / REQUEST_METHOD ...
query = parse_qs(os.environ.get("QUERY_STRING", ""))
name = query.get("name", ["world"])[0]
body = sys.stdin.read()  # request body; EOF marks its end

print("Content-Type: text/html; charset=utf-8")
print()
print("<!DOCTYPE html><html><body>")
print("<h1>Hello, %s!</h1>" % html.escape(name))
print("<pre>")
print("argv[0]        = %s" % html.escape(sys.argv[0]))
print("cwd            = %s" % html.escape(os.getcwd()))
for k in ("REQUEST_METHOD", "PATH_INFO", "QUERY_STRING", "CONTENT_TYPE", "CONTENT_LENGTH", "SERVER_PROTOCOL"):
    print("%-14s = %s" % (k, html.escape(os.environ.get(k, ""))))
print("body           = %s" % html.escape(body))
print("</pre></body></html>")
