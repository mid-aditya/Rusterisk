"""Smoke-test a locally built Rusterisk binary on temporary loopback listeners."""

import argparse
import contextlib
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import socket
import sqlite3
import subprocess
import tempfile
import time
import urllib.error
import urllib.request


def fresh_via(sock):
    return f"SIP/2.0/UDP 127.0.0.1:{sock.getsockname()[1]};branch=z9hG4bK{secrets.token_hex(8)}"


def send(sock, port, start, headers):
    payload = start + "\r\n" + "".join(f"{k}: {v}\r\n" for k, v in headers.items())
    sock.sendto((payload + "Content-Length: 0\r\n\r\n").encode(), ("127.0.0.1", port))


def receive(sock, port):
    raw, peer = sock.recvfrom(4096)
    assert peer == ("127.0.0.1", port), (peer, port)
    start, *lines = raw.decode().split("\r\n")
    headers = {}
    for line in lines:
        if not line:
            break
        name, _, value = line.partition(":")
        headers.setdefault(name.lower(), value.strip())
    return start, headers


def authenticated(sock, port, method, uri, headers, ext, password, expected):
    start = f"{method} {uri} SIP/2.0"
    via = fresh_via(sock)
    send(sock, port, start, {**headers, "Via": via, "CSeq": f"1 {method}"})
    challenge, reply = receive(sock, port)
    assert challenge.startswith("SIP/2.0 401 "), challenge
    if method == "INVITE":
        send(sock, port, f"ACK {uri} SIP/2.0", {**headers, "Via": via, "To": reply["to"], "CSeq": "1 ACK"})
    digest = reply["www-authenticate"]
    realm = re.search(r'realm="([^"]+)"', digest)[1]
    nonce = re.search(r'nonce="([^"]+)"', digest)[1]

    def sha(value):
        return hashlib.sha256(value.encode()).hexdigest()

    cnonce = secrets.token_hex(8)
    ha1 = sha(f"{ext}:{realm}:{password}")
    ha2 = sha(f"{method}:{uri}")
    response = sha(f"{ha1}:{nonce}:00000001:{cnonce}:auth:{ha2}")
    authorization = (
        f'Digest username="{ext}", realm="{realm}", nonce="{nonce}", uri="{uri}", '
        f'response="{response}", algorithm=SHA-256, qop=auth, nc=00000001, cnonce="{cnonce}"'
    )
    retry_via = fresh_via(sock)
    send(sock, port, start, {**headers, "Via": retry_via, "CSeq": f"2 {method}", "Authorization": authorization})
    actual, reply = receive(sock, port)
    assert actual.startswith(f"SIP/2.0 {expected} "), (method, actual)
    if method == "INVITE" and expected >= 300:
        send(sock, port, f"ACK {uri} SIP/2.0", {**headers, "Via": retry_via, "To": reply["to"], "CSeq": "2 ACK"})
    return retry_via


def call(port, source, password, phone, phone_password=None, hang_up=True):
    with socket.socket(type=socket.SOCK_DGRAM) as caller:
        caller.bind(("127.0.0.1", 0))
        caller.settimeout(3)
        target = "sip:1001@localhost"
        contact = f"<sip:1001@127.0.0.1:{phone.getsockname()[1]}>"
        if phone_password is not None:
            register = {"From": f"<{target}>;tag=registrar", "To": f"<{target}>", "Contact": contact, "Call-ID": "shared-register"}
            authenticated(phone, port, "REGISTER", f"sip:127.0.0.1:{port}", register, "1001", phone_password, 200)
        headers = {"From": f"<sip:{source}@localhost>;tag=caller", "To": f"<{target}>", "Call-ID": "shared-call", "Max-Forwards": "70"}
        authenticated(caller, port, "INVITE", target, headers, source, password, 100)
        invite, forwarded = receive(phone, port)
        assert invite.startswith("INVITE "), invite
        answer = {name: forwarded[name.lower()] for name in ("Via", "From", "To", "Call-ID", "CSeq")}
        send(phone, port, "SIP/2.0 200 OK", {**answer, "To": answer["To"] + ";tag=answered", "Contact": contact})
        status, reply = receive(caller, port)
        assert status.startswith("SIP/2.0 200 "), status
        dialog = {**headers, "To": reply["to"]}
        send(caller, port, f"ACK {target} SIP/2.0", {**dialog, "Via": fresh_via(caller), "CSeq": "2 ACK"})
        if hang_up:
            send(caller, port, f"BYE {target} SIP/2.0", {**dialog, "Via": fresh_via(caller), "CSeq": "3 BYE"})
            status, _ = receive(caller, port)
            assert status.startswith("SIP/2.0 200 "), status
        phone.recvfrom(4096)  # ACK
        if hang_up:
            phone.recvfrom(4096)  # BYE


def ranked_call(port, source, password, carriers, expected=100, cutoff=False, busy=False, single=False, cancel=False):
    with socket.socket(type=socket.SOCK_DGRAM) as caller:
        caller.bind(("127.0.0.1", 0))
        caller.settimeout(3)
        target = "sip:1234@localhost"
        headers = {
            "From": f"<sip:{source}@localhost>;tag=caller",
            "To": f"<{target}>",
            "Call-ID": "ranked-cancel" if cancel else "ranked-busy" if busy else "ranked-smoke",
            "Max-Forwards": "70",
            "X-Rusterisk-Route-Carrier": "caller-supplied",
        }
        via = authenticated(caller, port, "INVITE", target, headers, source, password, expected)
        if expected != 100:
            return
        if busy:
            attempts = [("carrier-a", "55234", "486 Busy Here")]
        elif single or cancel:
            attempts = [("carrier-a", "55234", "200 OK")]
        else:
            attempts = [("carrier-a", "55234", "503 Service Unavailable"), ("carrier-b", "66234", "200 OK")]
        for carrier, rewrite, status in attempts:
            sock = carriers[carrier]
            invite, forwarded = receive(sock, port)
            if invite.startswith("ACK ") and forwarded.get("call-id") == "ranked-busy":
                invite, forwarded = receive(sock, port)
            assert invite.startswith(f"INVITE sip:{rewrite}@"), invite
            assert forwarded["call-id"] == headers["Call-ID"], forwarded
            assert forwarded["x-rusterisk-route-carrier"] == carrier, forwarded
            answer = {name: forwarded[name.lower()] for name in ("Via", "From", "To", "Call-ID", "CSeq")}
            answer["To"] += f";tag={carrier}"
            if cancel:
                send(sock, port, "SIP/2.0 180 Ringing", answer)
                assert receive(caller, port)[0].startswith("SIP/2.0 180 ")
                send(caller, port, f"CANCEL {target} SIP/2.0", {**headers, "Via": via, "CSeq": "2 CANCEL"})
                assert receive(caller, port)[0].startswith("SIP/2.0 200 ")
                terminated, reply = receive(caller, port)
                assert terminated.startswith("SIP/2.0 487 "), terminated
                send(caller, port, f"ACK {target} SIP/2.0", {**headers, "Via": via, "To": reply["to"], "CSeq": "2 ACK"})
                cancelled, cancel_headers = receive(sock, port)
                assert cancelled.startswith("CANCEL "), cancelled
                send(sock, port, "SIP/2.0 200 OK", {
                    name: cancel_headers[name.lower()] for name in ("Via", "From", "To", "Call-ID", "CSeq")
                })
                return
            send(sock, port, f"SIP/2.0 {status}", answer)
            if not status.startswith("200"):
                ack, _ = receive(sock, port)
                assert ack.startswith(f"ACK sip:{rewrite}@"), ack
        result, reply = receive(caller, port)
        if busy:
            assert result.startswith("SIP/2.0 486 "), result
            send(caller, port, f"ACK {target} SIP/2.0", {**headers, "Via": via, "To": reply["to"], "CSeq": "2 ACK"})
            return
        assert result.startswith("SIP/2.0 200 "), result
        if cutoff:
            send(caller, port, f"ACK {target} SIP/2.0", {
                **headers, "To": reply["to"], "Via": fresh_via(caller), "CSeq": "2 ACK",
            })
            ack, _ = receive(sock, port)
            assert ack.startswith("ACK "), ack
            for endpoint in (caller, sock):
                bye, bye_headers = receive(endpoint, port)
                assert bye.startswith("BYE "), bye
                assert bye_headers["call-id"] == headers["Call-ID"], bye_headers
                send(endpoint, port, "SIP/2.0 200 OK", {
                    name: bye_headers[name.lower()] for name in ("Via", "From", "To", "Call-ID", "CSeq")
                })


def wait_for_journal(path):
    with contextlib.closing(sqlite3.connect(path)) as db:
        for _ in range(40):
            registrations = db.execute("SELECT count(*) FROM console_tenant_registrations").fetchone()[0]
            calls = db.execute("SELECT count(*) FROM console_tenant_cdrs WHERE answered_ms IS NOT NULL AND ended_ms = 0").fetchone()[0]
            if registrations == calls == 2:
                return
            time.sleep(0.05)
    raise AssertionError("registrations and active calls did not reach the journal")


def smoke(binary, snapshot=None):
    with contextlib.ExitStack() as stack:
        reserved = [stack.enter_context(socket.socket(type=kind)) for kind in (socket.SOCK_STREAM, *[socket.SOCK_DGRAM] * 3)]
        for sock in reserved:
            sock.bind(("127.0.0.1", 0))
        http_port, global_port, a_port, b_port = (sock.getsockname()[1] for sock in reserved)
    http = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def req(path, method="GET", token=None, payload=None, expected=200):
        headers = {"Content-Type": "application/json"}
        if token:
            headers["Authorization"] = "Bearer " + token
        body = json.dumps(payload).encode() if payload is not None else None
        query = urllib.request.Request(f"http://127.0.0.1:{http_port}{path}", method=method, data=body, headers=headers)
        try:
            response = http.open(query, timeout=2)
        except urllib.error.HTTPError as exc:
            response = exc
        with response:
            assert response.status == expected, (path, response.status, expected)
            return json.loads(response.read())

    @contextlib.contextmanager
    def boot(root, config, env):
        (root / "smoke.toml").write_text(config, encoding="utf-8")
        log_path = root / "startup.log"
        with log_path.open("wb") as log:
            process = subprocess.Popen([str(binary)], cwd=root, env=env, stdout=log, stderr=log)
            try:
                for _ in range(40):
                    if process.poll() is not None:
                        raise RuntimeError(log_path.read_text(errors="replace"))
                    try:
                        req("/ready")
                        break
                    except urllib.error.URLError:
                        time.sleep(0.1)
                else:
                    raise RuntimeError("PBX console did not become ready")
                yield
            finally:
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait(timeout=5)

    operator_pw, viewer_pw, jwt_secret = (secrets.token_hex(24) for _ in range(3))

    def token(user, password):
        return req("/api/v1/auth/login", "POST", payload={"username": user, "password": password})["token"]

    with tempfile.TemporaryDirectory(prefix="rusterisk-tenant-smoke-") as temporary:
        root = Path(temporary)
        env = {**os.environ, "RUSTERISK_CONFIG": str(root / "smoke.toml")}
        config = f'''[sip]
bind = "127.0.0.1:{global_port}"
[ws]
enabled = true
bind_addr = "127.0.0.1:{http_port}"
jwt_secret = "{jwt_secret}"
[[ws.user]]
username = "operator"
password = "{operator_pw}"
role = "admin"
[[ws.user]]
username = "tester"
password = "{viewer_pw}"
role = "viewer"
[tenancy]
state_path = "tenants.sqlite"
platform_subjects = ["operator"]
'''
        labs = (("lab-a", a_port, "1002"), ("lab-b", b_port, "1003"))
        with boot(root, config, env):
            operator = token("operator", operator_pw)
            for tenant, _, _ in labs:
                req("/api/v1/tenants", "POST", operator, {"id": tenant, "name": tenant}, 201)
            req("/api/v1/tenants/lab-a/members", "PUT", operator, {"subject": "tester", "role": "viewer"})
            profile = {"currency": "USD", "carriers": []}
            for carrier, rate, rewrite, priority in [("carrier-b", 300, "66", 0), ("carrier-a", 200, "55", 1)]:
                req(f"/api/v1/tenants/lab-a/rate-decks/{carrier}", "PUT", operator, {"rates": [{
                    "prefix": "1", "currency": "USD", "micros_per_minute": rate,
                    "effective_from": "1970-01-01T00:00:00Z",
                }]})
                profile["carriers"].append({
                    "id": carrier, "priority": priority,
                    "rewrite": {"prefix": "1", "replacement": rewrite},
                    "headers": [{"action": "set", "name": "X-Rusterisk-Route-Carrier", "value": carrier}],
                })
            req("/api/v1/tenants/lab-a/routing-profiles/wholesale", "PUT", operator, profile)
            req("/api/v1/tenants/lab-b/rate-decks/carrier-a", "PUT", operator, {"rates": [{
                "prefix": "1", "currency": "USD", "micros_per_minute": 200,
                "effective_from": "1970-01-01T00:00:00Z",
            }]})
            req("/api/v1/tenants/lab-b/routing-profiles/wholesale", "PUT", operator, {
                "currency": "USD", "carriers": [c for c in profile["carriers"] if c["id"] == "carrier-a"],
            })
        passwords = {}
        with contextlib.ExitStack() as clients:
            carriers = {key: clients.enter_context(socket.socket(type=socket.SOCK_DGRAM)) for key in ("carrier-a", "carrier-b")}
            for carrier in carriers.values():
                carrier.bind(("127.0.0.1", 0))
                carrier.settimeout(3)
            for tenant, port, source in labs:
                config += f'\n[[sip_lab_tenant]]\nid = "{tenant}"\nbind = "127.0.0.1:{port}"\n'
                if tenant == "lab-a":
                    targets = ", ".join(f'{key} = "127.0.0.1:{sock.getsockname()[1]}"' for key, sock in carriers.items())
                    config += f'[sip_lab_tenant.routing]\nprofile = "wholesale"\ntargets = {{ {targets} }}\n'
                    config += '[sip_lab_tenant.routing.carrier_limits]\ncarrier-a = { max_cps = 20, max_concurrent = 1 }\ncarrier-b = { max_concurrent = 1 }\n'
                    config += '[sip_lab_tenant.routing.breaker]\nsample_window = 2\nmin_samples = 2\ncooldown_secs = 30\nmax_failure_percent = 30\n'
                    config += '''[sip_lab_tenant.routing.prepaid]
currency = "USD"
credit_reference = "74c69348-41af-4215-ba60-fc95f5afc0f9"
credit_micros = 600
rates = [{ prefix = "1", currency = "USD", micros_per_minute = 60000, effective_from = "1970-01-01T00:00:00Z" }]
'''
                for ext in ("1001", source):
                    name = f"SMOKE_{tenant.replace('-', '_').upper()}_{ext}"
                    secret = secrets.token_hex(24)
                    env[name] = passwords[tenant, ext] = secret
                    config += f'[[sip_lab_tenant.account]]\nextension = "{ext}"\npassword_env = "{name}"\n'
            phones = {tenant: clients.enter_context(socket.socket(type=socket.SOCK_DGRAM)) for tenant, _, _ in labs}
            for phone in phones.values():
                phone.bind(("127.0.0.1", 0))
                phone.settimeout(3)
            with boot(root, config, env):
                for tenant, port, source in labs:
                    call(port, source, passwords[tenant, source], phones[tenant], passwords[tenant, "1001"], hang_up=False)
                wait_for_journal(root / "tenants.sqlite")
            with boot(root, config, env):
                operator, tester = token("operator", operator_pw), token("tester", viewer_pw)
                for tenant, port, source in labs:
                    path = f"/api/v1/tenants/{tenant}/cdrs"
                    records = req(path, token=operator)["cdrs"]
                    assert len(records) == 1 and records[0]["interrupted"] and records[0]["source"] == source, records
                    call(port, source, passwords[tenant, source], phones[tenant])  # No REGISTER after restart.
                    for _ in range(30):
                        records = req(path, token=operator)["cdrs"]
                        if len(records) == 2:
                            break
                        time.sleep(0.05)
                    assert len(records) == 2 and sum(record["interrupted"] for record in records) == 1, records
                    assert {record["call_id"] for record in records} == {"shared-call"}, records
                    assert {record["source"] for record in records} == {source}, records
                assert req("/api/v1/tenants/lab-a/cdrs", token=tester)["cdrs"][0]["source"] == "1002"
                req("/api/v1/tenants/lab-b/cdrs", token=tester, expected=404)
                ranked_call(b_port, "1003", passwords["lab-b", "1003"], carriers, expected=404)
                ranked_call(a_port, "1002", passwords["lab-a", "1002"], carriers, cancel=True)
                ranked_call(a_port, "1002", passwords["lab-a", "1002"], carriers, busy=True)
                with contextlib.closing(sqlite3.connect(root / "tenants.sqlite")) as db:
                    def wait_balance(expected):
                        for _ in range(20):
                            balance = db.execute("SELECT balance_micros, reserved_micros FROM console_prepaid_accounts WHERE tenant_id = ?", ("lab-a",)).fetchone()
                            if balance == expected:
                                return
                            time.sleep(0.05)
                        raise AssertionError((balance, expected))

                    wait_balance((600, 0))
                    ranked_call(a_port, "1002", passwords["lab-a", "1002"], carriers, cutoff=True)
                    ranked_call(a_port, "1002", passwords["lab-a", "1002"], carriers, expected=402)
                    wait_balance((0, 0))
                    for _ in range(20):
                        cost = db.execute('''SELECT w.carrier, w.currency, w.micros_per_minute, d.seconds, d.nanos, d.from_checkpoint
                            FROM console_wholesale_cost_basis w
                            JOIN console_wholesale_billed_duration d USING (tenant_id, reference)
                            JOIN console_prepaid_reservations r USING (tenant_id, reference)
                            JOIN console_tenant_cdrs c ON c.tenant_id = w.tenant_id AND c.id = w.reference
                            WHERE w.tenant_id = ? AND r.charged_micros = ? AND c.ended_ms > 0''', ("lab-a", 600)).fetchone()
                        if cost:
                            break
                        time.sleep(0.05)
                    assert cost == ("carrier-b", "USD", 300, 0, 600_000_000, 0), cost

            recovery_config = config.replace("74c69348-41af-4215-ba60-fc95f5afc0f9", "b144e5e6-6244-4ae8-9bd6-1ddb866128ac").replace("credit_micros = 600\n", "credit_micros = 5000\n")
            with boot(root, recovery_config, env):
                ranked_call(a_port, "1002", passwords["lab-a", "1002"], carriers)
                with contextlib.closing(sqlite3.connect(root / "tenants.sqlite")) as db:
                    for _ in range(20):
                        checkpoint = db.execute("SELECT u.checkpoint_ms FROM console_prepaid_usage u JOIN console_prepaid_reservations r USING (tenant_id, reference) WHERE u.tenant_id = ? AND r.charged_micros IS NULL", ("lab-a",)).fetchone()
                        if checkpoint and checkpoint[0] > 0:
                            break
                        time.sleep(0.05)
                    else:
                        raise AssertionError("active prepaid call did not reach its first checkpoint")
            with contextlib.closing(sqlite3.connect(root / "tenants.sqlite")) as db:
                reference, checkpoint_ms = db.execute("SELECT u.reference, u.checkpoint_ms FROM console_prepaid_usage u JOIN console_prepaid_reservations r USING (tenant_id, reference) WHERE u.tenant_id = ? AND r.charged_micros IS NULL", ("lab-a",)).fetchone()
            with boot(root, recovery_config, env):
                with contextlib.closing(sqlite3.connect(root / "tenants.sqlite")) as db:
                    charge = db.execute("SELECT charged_micros FROM console_prepaid_reservations WHERE tenant_id = ? AND reference = ?", ("lab-a", reference)).fetchone()
                    balance = db.execute("SELECT balance_micros, reserved_micros FROM console_prepaid_accounts WHERE tenant_id = ?", ("lab-a",)).fetchone()
                    assert charge == (checkpoint_ms,), charge
                    assert balance == (5000 - checkpoint_ms, 0), balance
                    cdr = db.execute("SELECT c.call_id, c.ended_ms FROM console_tenant_cdrs c JOIN console_tenant_interrupted_calls i USING (tenant_id, id) WHERE c.tenant_id = ? AND c.id = ?", ("lab-a", reference)).fetchone()
                    assert cdr and cdr[0] == "ranked-smoke" and cdr[1] > 0, cdr

            postpaid_carrier = clients.enter_context(socket.socket(type=socket.SOCK_DGRAM))
            postpaid_carrier.bind(("127.0.0.1", 0))
            postpaid_carrier.settimeout(3)
            postpaid = {"carrier-a": postpaid_carrier}
            postpaid_config = recovery_config + f'''
[sip_lab_tenant.routing]
profile = "wholesale"
targets = {{ carrier-a = "127.0.0.1:{postpaid_carrier.getsockname()[1]}" }}
[sip_lab_tenant.routing.carrier_limits]
carrier-a = {{ max_cps = 20, max_concurrent = 1 }}
[sip_lab_tenant.routing.postpaid]
currency = "USD"
minor_digits = 2
tax_basis_points = 1000
limit_minor = 660
rates = [{{ prefix = "1", currency = "USD", micros_per_minute = 600000000, effective_from = "1970-01-01T00:00:00Z" }}]
'''
            with boot(root, postpaid_config, env):
                ranked_call(b_port, "1003", passwords["lab-b", "1003"], postpaid, single=True, cutoff=True)
                ranked_call(b_port, "1003", passwords["lab-b", "1003"], postpaid, expected=402)
                with contextlib.closing(sqlite3.connect(root / "tenants.sqlite")) as db:
                    for _ in range(40):
                        usage = db.execute('''SELECT u.net_micros, p.authorized_ms, c.answered_ms
                            FROM console_postpaid_items u
                            JOIN console_postpaid_call_pricing p ON p.tenant_id = u.tenant_id AND p.reference = u.cdr_id
                            JOIN console_tenant_cdrs c ON c.tenant_id = u.tenant_id AND c.id = u.cdr_id
                            WHERE u.tenant_id = ?''', ("lab-b",)).fetchone()
                        if usage:
                            break
                        time.sleep(0.05)
                    assert usage and usage[:2] == (6_000_000, 600) and usage[2] is not None, usage
                    cost = db.execute('''SELECT w.carrier, w.currency, w.micros_per_minute
                        FROM console_wholesale_cost_basis w
                        JOIN console_postpaid_items i ON i.tenant_id = w.tenant_id AND i.cdr_id = w.reference
                        WHERE w.tenant_id = ?''', ("lab-b",)).fetchone()
                    assert cost == ("carrier-a", "USD", 200), cost
            postpaid_config = postpaid_config.replace("limit_minor = 660\n", "limit_minor = 5500\n")
            with boot(root, postpaid_config, env):
                ranked_call(b_port, "1003", passwords["lab-b", "1003"], postpaid, single=True)
                with contextlib.closing(sqlite3.connect(root / "tenants.sqlite")) as db:
                    for _ in range(20):
                        checkpoint = db.execute('''SELECT p.checkpoint_ms FROM console_postpaid_call_pricing p
                            JOIN console_postpaid_reservations r USING (tenant_id, reference)
                            WHERE p.tenant_id = ? AND r.charged_micros IS NULL''', ("lab-b",)).fetchone()
                        if checkpoint and checkpoint[0] > 0:
                            break
                        time.sleep(0.05)
                    else:
                        raise AssertionError("active postpaid call did not reach its first checkpoint")
            with contextlib.closing(sqlite3.connect(root / "tenants.sqlite")) as db:
                reference, checkpoint_ms = db.execute('''SELECT p.reference, p.checkpoint_ms FROM console_postpaid_call_pricing p
                    JOIN console_postpaid_reservations r USING (tenant_id, reference)
                    WHERE p.tenant_id = ? AND r.charged_micros IS NULL''', ("lab-b",)).fetchone()
            with boot(root, postpaid_config, env):
                with contextlib.closing(sqlite3.connect(root / "tenants.sqlite")) as db:
                    item = db.execute('''SELECT u.net_micros FROM console_postpaid_items u
                        JOIN console_tenant_interrupted_calls i ON i.tenant_id = u.tenant_id AND i.id = u.cdr_id
                        WHERE u.tenant_id = ? AND u.cdr_id = ?''', ("lab-b", reference)).fetchone()
                    assert item == (checkpoint_ms * 10_000,), item
                    duration = db.execute("SELECT seconds, nanos, from_checkpoint FROM console_wholesale_billed_duration WHERE tenant_id = ? AND reference = ?", ("lab-b", reference)).fetchone()
                    assert duration == (checkpoint_ms // 1000, (checkpoint_ms % 1000) * 1_000_000, 1), duration
                    assert db.execute("SELECT reserved_minor FROM console_postpaid_accounts WHERE tenant_id = ?", ("lab-b",)).fetchone() == (0,)
                operator = token("operator", operator_pw)
                tester = token("tester", viewer_pw)
                bill_path = "/api/v1/tenants/lab-b/billing"
                balance = req(f"{bill_path}/balance", token=operator)
                assert balance["prepaid"] is None and balance["postpaid"]["reserved_minor"] == "0", balance
                end = time.time_ns() // 1_000_000 + 1000
                cdrs = req(f"{bill_path}/cdrs?from_ms=0&until_ms={end}", token=operator)["cdrs"]
                assert len(cdrs) == 2 and all(cdr["billing_mode"] == "postpaid" for cdr in cdrs), cdrs
                recovered = next(cdr for cdr in cdrs if cdr["id"] == reference)
                assert recovered["interrupted"] and recovered["duration"]["from_checkpoint"], recovered
                assert recovered["retail_micros"] == str(checkpoint_ms * 10_000), recovered
                req(f"{bill_path}/balance", token=tester, expected=403)
            if snapshot is not None:
                snapshot.touch(exist_ok=False)
                with contextlib.closing(sqlite3.connect(root / "tenants.sqlite")) as source, contextlib.closing(sqlite3.connect(snapshot)) as destination:
                    source.backup(destination)
    print("PASS: same extension and Call-ID across tenants, restored UDP contacts, interrupted CDRs, fresh calls, denied cross-tenant read")
    print("PASS: persisted tenant profile and rates drove loopback INVITE ranking, rewrite, header edits, and 503 failover")
    print("PASS: prepaid released unanswered credit, ended both legs at the credit limit, blocked new outbound calls, and settled only saved usage after restart")
    print("PASS: postpaid enforced the tax-inclusive limit, linked usage to its tenant CDR, and recovered the interrupted charge")
    print("PASS: configured carrier limits allowed slot reuse after CANCEL and final failure")
    print("PASS: billed calls persisted the answering carrier and its wholesale rate, including after failover")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="Path to the built pbx-server executable")
    parser.add_argument("--snapshot", type=Path, help="Write only the disposable tenant SQLite database to a new file for reconciliation tests")
    args = parser.parse_args()
    smoke(args.binary.resolve(strict=True), args.snapshot)
