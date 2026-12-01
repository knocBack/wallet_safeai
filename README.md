# Wallet

Run the wallet API:

```sh
cargo run
```

The API listens on `http://127.0.0.1:3000`. Set `DATABASE_URL` to use a different
SQLite file. The default is `sqlite://wallet.db`.

Import the [Wallet API Postman collection](postman/wallet.postman_collection.json)
and run the whole collection in order with the Collection Runner. It creates two
accounts per run and checks payments, retries, refusals, and final balances.
Use a test database. The collection writes transactions and audit rows.

With the API running, you can also run the collection from the terminal:

```sh
npx --yes newman@6 run postman/wallet.postman_collection.json --bail
```

Set the collection's `base_url` variable if the API is running elsewhere.
