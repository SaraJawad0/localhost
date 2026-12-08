#!/usr/bin/env python3
import os
import sys

body = sys.stdin.buffer.read()
sys.stdout.write("Content-Type: text/plain\r\n\r\n")
sys.stdout.write("method=%s length=%d\n" % (os.environ.get("REQUEST_METHOD"), len(body)))
sys.stdout.flush()
sys.stdout.buffer.write(body)
