# Reth 2.12.1 compatibility ports

This experimental branch keeps one Reth source and one evm2 1.0.0 across the
embedded L1, L2, follower and signer. The [Reth patches](reth/README.md)
have their own locked workspace.

The [Stateless libraries](https://github.com/eez-association/stateless/tree/9dd4cb3840b3b0535daae436ed44b9c3b1a04c0d)
are pinned locally with their MIT and Apache licenses. Their original manifest
pins incompatible Reth, Alloy and evm2 types. The port uses the root lockfile
and passes separate branch and extension nodes to Reth's sparse trie.

The Hoodi branch omits Gnosis execution and its dependencies. Use the original
branch for Chiado.
