# Discv5

Node Discovery Protocol v5.1: wire codec, sans-IO protocol service and the `Discv5` handle that
runs it on UDP sockets and feeds discovered peers to reth's networking.

## Credits

Based on [sigp/discv5](https://github.com/sigp/discv5) by Sigma Prime, the crate reth ran before: its
configuration, routing table rules, address votes and defaults are kept. The protocol code is written
against the spec. The routing table, `reth-net-kbucket`, is a port of that crate's `kbucket` module
and is licensed under Apache-2.0 like it.
