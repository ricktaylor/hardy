"""A minimal TCPCLv4 (RFC 9174) client for the logging lab.

usage: tcpcl.py HOST PORT NODE_ID MODE
  contact   send the contact header only, then close
  hello     negotiate a session, then end it with SESS_TERM
  garbled   negotiate a session, send one transfer that is not a bundle, then end it
"""

import socket
import struct
import sys
import time

host, port, node, mode = sys.argv[1], int(sys.argv[2]), sys.argv[3].encode(), sys.argv[4]
sock = socket.create_connection((host, port), timeout=3)
sock.sendall(b"dtn!" + bytes([4, 0]))
if mode != "contact":
    # SESS_INIT: keepalive 0 (off), segment MRU, transfer MRU, node ID, no extensions.
    sock.sendall(struct.pack(">BHQQH", 7, 0, 1 << 20, 1 << 20, len(node)) + node + struct.pack(">I", 0))
    time.sleep(0.3)
if mode == "garbled":
    # A CBOR indefinite array, as a bundle starts, followed by bytes that are not a primary block.
    data = b"\x9f\x89\x07garbage that is not a bundle\xff"
    # XFER_SEGMENT: START|END, transfer 1, no extensions.
    sock.sendall(struct.pack(">BBQIQ", 1, 3, 1, 0, len(data)) + data)
    time.sleep(0.5)
if mode != "contact":
    sock.sendall(struct.pack(">BBB", 5, 0, 0))  # SESS_TERM, reason Unknown
    try:
        while sock.recv(4096):
            pass
    except OSError:
        pass
sock.close()
