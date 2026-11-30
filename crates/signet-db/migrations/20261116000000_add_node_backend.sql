-- The node implementation an environment runs. `bitcoind` is Bitcoin
-- Core; `rbitcoin` is the Rust node with built-in Esplora and Electrum.
alter table environments
    add column node_backend text not null default 'bitcoind'
    check (node_backend in ('bitcoind', 'rbitcoin'));
