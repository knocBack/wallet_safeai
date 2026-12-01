"""Send 20 simultaneous transfers from a wallet that can fund only 10."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from threading import Barrier
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen
from uuid import uuid4


TRANSFERS = 20
FUNDS = 10


def request(base_url, method, path, payload=None):
    headers = {}
    data = None
    if payload is not None:
        headers = {
            "Content-Type": "application/json",
            "Idempotency-Key": str(uuid4()),
        }
        data = json.dumps(payload).encode()
    outgoing = Request(base_url + path, data, headers, method=method)
    try:
        with urlopen(outgoing, timeout=15) as reply:
            return reply.status, json.load(reply)
    except HTTPError as error:
        with error:
            return error.code, json.load(error)


def check_load(base_url):
    def expect(method, path, status, payload=None):
        actual, body = request(base_url, method, path, payload)
        if actual != status:
            raise ValueError(f"{method} {path}: expected HTTP {status}, got {actual}: {body}")
        return body

    def balance(account):
        return expect("GET", f"/accounts/{account}", 200)["balance"]

    source = expect("POST", "/accounts", 201)["id"]
    destination = expect("POST", "/accounts", 201)["id"]
    expect("POST", f"/accounts/{source}/deposits", 200, {"amount": FUNDS})
    before = balance(source) + balance(destination)

    payload = {"from": source, "to": destination, "amount": 1}
    start = Barrier(TRANSFERS, timeout=15)

    def transfer(_):
        start.wait()
        return request(base_url, "POST", "/transfers", payload)

    with ThreadPoolExecutor(max_workers=TRANSFERS) as workers:
        replies = list(workers.map(transfer, range(TRANSFERS)))

    succeeded = sum(status == 200 for status, _ in replies)
    refused = sum(
        status == 422 and body.get("error", {}).get("code") == "insufficient_funds"
        for status, body in replies
    )
    source_balance, destination_balance = balance(source), balance(destination)
    after = source_balance + destination_balance
    print(f"{TRANSFERS} parallel transfers: {succeeded} accepted, {refused} refused for insufficient funds")
    print(f"Total: {before} paise before, {after} after. Final balances: {source_balance}, {destination_balance}.")

    if (succeeded, refused, before, source_balance, destination_balance) != (
        FUNDS, TRANSFERS - FUNDS, FUNDS, 0, FUNDS
    ):
        unexpected = [
            (status, body) for status, body in replies
            if status != 200 and (status != 422 or body.get("error", {}).get("code") != "insufficient_funds")
        ]
        raise ValueError(f"unexpected load results. Other replies: {unexpected}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-url", default="http://127.0.0.1:3000")
    try:
        check_load(parser.parse_args().base_url.rstrip("/"))
    except (OSError, URLError, ValueError, KeyError) as error:
        parser.exit(1, f"wallet load check failed: {error}\n")


if __name__ == "__main__":
    main()
