# Read-only examples

Check permissions and schema for the chosen tool as described in
[the skill](../SKILL.md). The example slippage is 50 basis points (0.5%).
Before requesting a quote, check the exact payload with
`bitpont_validateArguments`. Replace the operation name only, leaving the
JSON unchanged. Proceed only when the validation result has `valid: true`.

## Swap 0.1 SOL for USDC on Solana

```bash
bitpont-mcp-cli bitpont_validateArguments '{"name":"bitpont_solQuote","arguments":{"inputMint":"So11111111111111111111111111111111111111112","outputMint":"EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v","amount":"100000000","slippageBps":50}}'
bitpont-mcp-cli bitpont_callTool '{"name":"bitpont_solQuote","arguments":{"inputMint":"So11111111111111111111111111111111111111112","outputMint":"EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v","amount":"100000000","slippageBps":50}}'
```

The example sells 100,000,000 lamports. Check both mints and the echoed
amount. For this output mint divide `data.outAmount` and `data.minOut` by
1,000,000 to display USDC. Require a positive minimum no greater than the
expected output and `data.submitted == false`. Show the quote fee when
provided. [Review SOL to USDC](https://www.bitpont.com/swap/sol/usdc/).

## Bridge 100 USDC from Base to Solana

```bash
bitpont-mcp-cli bitpont_callTool '{"name":"bitpont_bridgeQuote","arguments":{"sourceChain":"evm:8453","destinationChain":"solana:mainnet","from":"0x833589fcd6edb6e08f4c7c32d4f71b54bda02913","to":"EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v","amount":"100000000","slippageBps":50}}'
```

Here the same integer means 100 USDC. Both assets use six decimals.
Check the returned source and destination chains, token addresses, amount,
`data.submitted == false` and expiry. Reject an expired quote. Display
`outAmount` and `minOut` in USDC. Report any `additionalSourceFee` in its
own symbol using its own decimals. Never subtract an ETH charge from a
USDC amount. [Review the bridge](https://www.bitpont.com/bridge/base/usdc/solana/usdc/).

## Split 100 USDC between two cost centers

```bash
bitpont-mcp-cli bitpont_callTool '{"name":"bitpont_treasuryWeightedPayout","arguments":{"amount":"100","members":[{"id":"A","weight":1},{"id":"B","weight":2}]}}'
```

The amount here is **100 displayed USDC**. Use non-identifying labels
and positive integer weights. Match by ID even if the order changes.
The example allocates 33.333333 USDC to A and 66.666667 to B. Check the
sum using millionths before displaying the result. No payment has been
created. To enter recipients, use [bulk payments](https://www.bitpont.com/treasury/bulk-payments/)
or [Solana bulk payments](https://www.bitpont.com/treasury/solana-bulk-payments/).
