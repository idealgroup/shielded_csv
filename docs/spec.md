# Shielded CSV protocol specification

*Authored by: https://ideal.group/*
*Last revised: 14 Dec 2026*

Shielded CSV is a private payments protocol designed for high throughput and low latency. Accounts keep their state and validity proofs off-chain and exchange coins directly. Each account finalises its state by publishing a short commitment on-chain, preventing it from finalising conflicting histories.

BTC enters through L1 deposits, which consensus finalises as outgoing coins of a public deposit account. BTC leaves through withdrawals: coins addressed to commitments to L1 output scripts. The bridge holds the deposited BTC and pays those scripts once the coins are finalised.

This document specifies a minimum viable Shielded CSV metaprotocol on Bitcoin. It treats cryptographic primitives, including zk-SNARKs, as black boxes.

Read the [Overview](#overview) for the concepts and payment flows, then the [Specification](#specification) for the data structures and ledger rules. The [Relations](#relations) define the proof constraints; both Specification and Relations are normative. [Operation](#operation) explains how nodes and wallets use them, including trust assumptions, and [Future work](#future-work) lists unresolved extensions.

## Overview

Begin with [accounts and coins](#accounts-and-coins) to understand private state and value transfers, then [sigils and finalisation](#sigils-and-finalisation) to see how that state is committed on-chain. The [payment](#payment-flow) and [deposit](#deposit-flow) flows put these concepts together. Use the [notation guide](#notation-guide) as a reference for the formal sections.

### Accounts and coins

An account’s state is private to its owner. It holds a balance, the coins received, the coins sent since its last finalisation, a record of its finalisations, and an **account proof** that every transition producing it was valid. Transitions happen off-chain. $\mathsf{Send}$ debits the balance and appends outgoing **coins**, values addressed to recipients. $\mathsf{Receive}$ credits a coin once it is shown to lie in a sender state that has been finalised. The account proof stays with its owner and is extended at each transition. What a sender hands over is a **prepare proof**, which states one digest about the sender’s state, so a recipient verifies one proof rather than the sender’s history.

Consensus prevents an account from finalising conflicting states and spending the same balance twice. An account may perform multiple off-chain transitions between finalisations. It finalises the resulting state by publishing a **sigil** that nullifies its previously finalised state and commits to the new one.

### Sigils and finalisation

An outgoing coin becomes receivable when the sender publishes a sigil committing to it. To finalise again, the account must publish under a key that has not appeared on-chain since its last finalisation.

The sigil for the account’s $i$-th finalisation commits to the resulting state:

$$
\xi_i=(P_i,\mathsf{cm}(\Sigma_i),\mathsf{anchor}_i,\mathsf{sig}_i).
$$

Here, $P_i$ nullifies the previous committed account state, and $\mathsf{cm}(\Sigma_i)$ commits to the state being finalised.

For one account, the off-chain state sequence is:

$$
\dots
\rightarrow \sigma_{i,1}
\rightarrow \dots
\rightarrow \sigma_{i,j_i}
\overset{\Pi_i(\ell_i)}{\twoheadrightarrow}
\sigma_{i+1,1}
\rightarrow \dots
$$

The state $\Sigma_i=\sigma_{i,j_i}$ is the state committed by the published sigil. The double arrow denotes $\mathsf{Ratchet}$. It verifies finalisation, records it in the account, and advances the account’s keys and anchor.

The diagram shows two successive finalisations, their committed states and sigils, and the ratchets that follow. $\mathsf{Ratchet}$ sets the anchor to the root $\ell_i$ the sigil was published in. Between finalisations, $\mathsf{Exclude}$ moves it forward, to $\ell_i'$, over blocks it proves free of the account’s current key, and the account signs its next sigil at that anchor.

$$
\begin{tikzpicture}[
  font=\small,
  boxed/.style={text=black!95},
  state/.style={draw, dashed, rounded corners=2pt, minimum width=3.3cm, align=center, inner sep=6pt, boxed},
  final/.style={state, solid},
  sigil/.style={draw, rounded corners=3pt, inner sep=6pt, boxed},
  e1/.style={fill=green!14}, e2/.style={fill=violet!12}, e3/.style={fill=blue!12},
  c1/.style={fill=green!32}, c2/.style={fill=violet!26},
  edge/.style={thick, ->, >=stealth},
  lbl/.style={font=\scriptsize\itshape},
  fields/.style={font=\scriptsize},
]

% ---------------- Off-chain states ----------------
\node[state, e1] (s1m) at (0, 0)
  {$\sigma_{1,m}$\\[3pt] \begin{tabular}{@{}l@{}}\scriptsize$\mathsf{anchor}=\ell_0'$\\\scriptsize$\mathsf{pubkey}=P_1$\\\scriptsize$\mathsf{nullifier}=P_2$\end{tabular}};
\node[state, e2] (s21) at (5.2, 0)
  {$\sigma_{2,1}$\\[3pt] \begin{tabular}{@{}l@{}}\scriptsize$\mathsf{anchor}=\ell_1$\\\scriptsize$\mathsf{pubkey}=P_2$\\\scriptsize$\mathsf{nullifier}=P_3$\end{tabular}};
\node (dots) at (8.3, 0) {$\cdots$};
\node[state, e2] (s2n) at (11.4, 0)
  {$\sigma_{2,n}$\\[3pt] \begin{tabular}{@{}l@{}}\scriptsize$\mathsf{anchor}=\ell_1'$\\\scriptsize$\mathsf{pubkey}=P_2$\\\scriptsize$\mathsf{nullifier}=P_3$\end{tabular}};
\node[state, e3] (s31) at (16.6, 0)
  {$\sigma_{3,1}$\\[3pt] \begin{tabular}{@{}l@{}}\scriptsize$\mathsf{anchor}=\ell_2$\\\scriptsize$\mathsf{pubkey}=P_3$\\\scriptsize$\mathsf{nullifier}=P_4$\end{tabular}};

% ---------------- Committed states ----------------
\node[final, c1] (S1) at (0, 3.3)
  {$\Sigma_1=\sigma_{1,m}$\\[3pt] \begin{tabular}{@{}l@{}}\scriptsize$\mathsf{anchor}=\ell_0'$\\\scriptsize$\mathsf{pubkey}=P_1$\\\scriptsize$\mathsf{nullifier}=P_2$\end{tabular}};
\node[final, c2] (S2) at (11.4, 3.3)
  {$\Sigma_2=\sigma_{2,n}$\\[3pt] \begin{tabular}{@{}l@{}}\scriptsize$\mathsf{anchor}=\ell_1'$\\\scriptsize$\mathsf{pubkey}=P_2$\\\scriptsize$\mathsf{nullifier}=P_3$\end{tabular}};

% ---------------- Sigils on the DA layer ----------------
\node[sigil, c1] (X1) at (0, 6.4) {$\xi_1=(P_1,\mathsf{cm}(\Sigma_1),\mathsf{anchor}_1,\mathsf{sig}_1)$};
\node[lbl, above=2pt of X1] {accepted in the block with ledger root $\ell_1$};
\node[sigil, c2] (X2) at (11.4, 6.4) {$\xi_2=(P_2,\mathsf{cm}(\Sigma_2),\mathsf{anchor}_2,\mathsf{sig}_2)$};
\node[lbl, above=2pt of X2] {accepted in the block with ledger root $\ell_2$};

\draw[dashed] (-2.2, 5.0) -- (18.8, 5.0);
\node[lbl, anchor=south east] at (18.8, 5.05) {on-chain};
\node[lbl, anchor=north east] at (18.8, 4.95) {off-chain};

% ---------------- Transitions ----------------
\draw[edge] (s1m.north) -- (S1.south) node[midway, right=3pt, lbl, align=left] {finalise};
\draw[edge] (S1.north) -- (X1.south) node[midway, right=3pt, lbl] {sign and publish};
\draw[edge] (X1.east) -| (3.2, 0) -- (s21.west);
\node[lbl, anchor=east] at (3.05, -0.7) {Ratchet};
\node[lbl, align=left, anchor=west] at (3.3, 1.4) {verifies $\Pi_1$ under $\ell_1$};

\draw[edge] (s21.east) -- (dots.west);
\draw[edge] (dots.east) -- (s2n.west);
\node[lbl, align=center] at (8.3, 1.45) {Send, Receive,\\Exclude};

\draw[edge] (s2n.north) -- (S2.south) node[midway, right=3pt, lbl] {finalise};
\draw[edge] (S2.north) -- (X2.south) node[midway, right=3pt, lbl] {sign and publish};
\draw[edge] (X2.east) -| (14.6, 0) -- (s31.west);
\node[lbl, anchor=east] at (14.45, -0.7) {Ratchet};
\node[lbl, align=left, anchor=west] at (14.7, 1.4) {verifies $\Pi_2$ under $\ell_2$};

\end{tikzpicture}
$$

Borrowing from the [Tachyon](https://tachyon.z.cash/) design, consensus prunes historical sigil data. It guarantees nullifier uniqueness only within a recent window. For older sigils, clients obtain exclusion proofs from other services, such as a verifiable RPC (vRPC).

### L2 blocks and sequencing

The ledger advances in **L2 blocks** (Shielded CSV blocks), each containing at least one accepted sigil. Bitcoin’s **L1 blocks** arrive about every ten minutes, on average ($T_{\mathsf{L1}}$). The **L2 block time** $T_{\mathsf{L2}}$ is the minimum interval between L2 blocks. Each deployment chooses a **sequencing mode**, which determines who orders sigils into blocks:

| Property | L1 sequencing | Validator sequencing |
| --- | --- | --- |
| Orders sigils (sequencer) | L1 block producers, through DA order | Validator |
| Admits sigils and signs receipts | Publisher | Validator, through its publisher |
| Posts to Bitcoin | Publisher posts sigil bundles | Validator posts batches of L2 blocks |
| Signs ledger roots | Validator, after deriving the ledger from L1 | Validator, before posting blocks to L1 |
| Creates an L2 block | From a DA block with accepted sigils, including any deposit sigil | From admitted sigils, at most once per $T_{\mathsf{L2}}$ |
| Empty input | A DA block with no accepted sigils produces no L2 block | No L2 block while there is nothing to include |
| L2 block time | $T_{\mathsf{L2}}\ge T_{\mathsf{L1}}$; not a deployment parameter | A deployment parameter; may be shorter than $T_{\mathsf{L1}}$ |
| Confirmation order | Preconfirmation → first L1 confirmation → L2 confirmation | Preconfirmation → L2 confirmation → first L1 confirmation |
| Additional trust before L1 publication | No validator-chosen ordering; light clients still trust signed roots | Validator must make signed blocks available and avoid conflicting blocks |
| Deposits | Defined in this version | Future work, except the [genesis deposit](#genesis-deposit) |

In either mode, senders submit to the [publisher](#publisher). Under L1 sequencing, the validator signs roots every full node can derive from L1; it does not order sigils. Under validator sequencing, the publisher runs with the validator and passes sigils to it.

An L2 block’s **ordinal** is its zero-based position in the ledger’s history tree: genesis has ordinal 0, followed by L2 blocks 1, 2, and so on. This is the block’s **Shielded CSV height**, used to count the $A$- and $B$-block windows.

Its **L1 confirmation height** is the height of the L1 block carrying it, where its sigils receive their first L1 confirmation (see [Confirmations](#confirmations)). The ledger leaf stores this L1 height under L1 sequencing and the ordinal under validator sequencing (see [Ledger accumulator](#ledger-accumulator)).

The validator posts consecutive L2 blocks in a **batch**: one DA payload carrying each block's sigils together with the ledger root after it. Under validator sequencing the validator is also the publisher, so a block carries no publisher key or signature of its own. The validator signs each block as a whole, with a Schnorr signature over

$$
\mathsf{H}_{\mathsf{blk}}(\mathsf{net},\ h,\ m,\ \ell),
$$

where $\mathsf{net}$ is the [network identity](#parameters), $h$ the block’s height, $m$ a domain-separated digest of the block’s sigils in their canonical encoding and $\ell$ the ledger root after the block. $\mathsf{H}_{\mathsf{blk}}$ has a domain separator of its own, distinct from those of a signed bundle, a signed root and a receipt. This signature is the only one over a block. It needs no publisher field: under validator sequencing the network identity names the validator as both publisher and sequencer. A block signature verifies only under the network identity the validator signed. A different protocol version or DA identifier changes that identity even when both deployments use the same keys. Apart from the identity, which a full node derives from its own parameters, everything signed is in the batch. A full node therefore checks a block’s signature without the blocks that come before it, and the height a batch states for a block is the validator’s, not the poster’s. This mode does not bind an L2 block to the L1 state it was built against. Deposits and forced inclusion need that binding and remain future work.

**Trust.** Until a batch reaches L1, the validator is the only source of its L2 blocks. Full nodes can verify the validator’s signatures but cannot independently check the roots. The protocol trusts the validator to make signed blocks available and to sign only one block at each height. It can:

* withhold a signed block, keeping its confirmed payments invisible to others;
* sign conflicting blocks, orphaning wallets that ratcheted or received coins on the losing history; or
* stop producing blocks.

The validator controls how long this window lasts. Under L1 sequencing, L1 orders sigils before the validator signs roots: a publisher can delay publication but cannot choose different histories for different parties. Once a batch reaches L1, its contents and order are public. Two signed roots at one height provide transferable evidence of equivocation, but this version defines no penalty for equivocation or withholding (see [Future work](#future-work)).

### Payment flow

Suppose Alice pays Bob. Alice creates a coin addressed to Bob and debits her private balance. She prepares a sigil committing to that state and gives Bob the coin’s handoff. Once the sigil is published, Bob checks the coin against the publication and credits his balance; Alice ratchets her own account separately.

> **Send** (create coin) → **Prepare** (commit to state) → **Publish** (finalise coin) → **Receive** (check the coin and credit balance)

1. The sender creates outgoing coins using $\mathsf{Send}$.
2. The sender catches its account up with $\mathsf{Exclude}$, so that its anchor is its ledger state $\ell_t$, proves $\mathsf{Prepare}$ with $f=\mathsf{false}$, giving the prepare proof $\pi_{\mathsf{prep}}$, and signs its sigil at anchor $\ell_t$.
3. The sender submits the sigil and obtains a receipt (see [Preconfirmations](#preconfirmations)).
4. The sender gives each recipient its **coin**: $\pi_{\mathsf{prep}}$, the coin’s outgoing leaf, its path and index in the pending tree $\pi_{\mathsf{prep}}$ names, and the receipt, encrypted to the recipient’s mailbox key (see [Courier messages](#courier-messages)).
5. The recipient verifies the handoff and receipt, checking that the coin is addressed to it and that the sigil’s anchor is a ledger root of its own network (see the wallet’s [confirmation checks](#confirmations-1)). The incoming payment is now preconfirmed.
6. Once the sigil is published, anyone with the handoff data can fetch its publication proof from the ledger.
7. The recipient checks the coin with that publication and credits it using $\mathsf{Receive}$.
8. The sender applies $\mathsf{Ratchet}$ before publishing its next sigil.

The sender may go offline after step 4. Anyone with the handoff data can check the same coin; it does not depend on the sender’s $\mathsf{Ratchet}$, which advances only the sender’s account. A coin carries no proof of its own: the prepare proof and the hash paths are all it is.

Once the sender has ratcheted, it can deliver any coin it sent again, however long ago, with a prepare proof with $f=\mathsf{true}$ over the finalisation that holds it, read from its account. That coin needs no publication proof, since the sender’s $\mathsf{Ratchet}$ already checked the publication (see [Prepare](#1-prepare)).

> **Note — Publisher fees.** Publisher fees will use this property. A fee is an outgoing coin to the publisher in the committed state. The publisher checks its coin using $\pi_{\mathsf{prep}}$ and the sigil’s publication proof. Fees are not otherwise specified in this version.

If $\xi$ expires unpublished, the sender can prove its expiry and non-inclusion, then replace it with a sigil that includes the same coins (see [Signing and retries](#signing-and-retries)). The sender hands each recipient the new $\pi_{\mathsf{prep}}$.

### Confirmations

A payment passes through three kinds of confirmation, each a statement about the sigil that finalises it:

1. **Preconfirmation.** The admitting party has promised that consensus will accept the sigil (see [Preconfirmations](#preconfirmations)).
2. **L2 confirmation.** A publication proof places the sigil under a ledger root the validator has signed, or under a prefix of one. Under validator sequencing, this precedes the first L1 confirmation; under L1 sequencing, this follows it, because the validator signs only after the carrying L1 block exists.
3. **L1 confirmations.** The sigil has $k$ L1 confirmations when the DA transaction carrying it has $k$ confirmations on Bitcoin.

Light clients treat L2 confirmation as final under the [validator trust assumptions](#validator). Receiving a coin does not require the sender to ratchet its account.

#### Preconfirmations

A sigil is **preconfirmed** when the **admitting party** returns a signed [receipt](#receipt) promising that consensus will accept it. This party is the publisher under L1 sequencing and the validator under validator sequencing. Wallets pin its **receipt key**.

1. The sender signs its sigil, records it as its account’s single live sigil, and submits it to the publisher. Under validator sequencing, the publisher forwards it to the validator.
2. The admitting party checks that consensus would accept the sigil in the next L2 block, admitting at most one live sigil per nullifier. The admitting party durably records the sigil and signs a receipt, which the publisher returns to the sender. The sender may replace a sigil under the same key after proving both anchor expiry and non-inclusion (see [Signing and retries](#signing-and-retries)).
3. The sender verifies the receipt against its live sigil and pinned receipt key, then stores it. The payment is now preconfirmed. Recipients receive the same assurance through the [payment handoff](#payment-flow).
4. The sigil is posted to the DA layer in a bundle or L2 block. If publication is lost, the responsible [publisher](#publisher) or [validator](#validator) resubmits the same bytes.

A receipt does not establish publication. The account makes no further transition until the sigil is published and ratcheted on.

### Deposit flow

BTC enters Shielded CSV through an L1 transaction paying $\mathsf{BRIDGE\_SCRIPT}$. Since L1 Bitcoin is also the DA layer, consensus sees the deposit in the block that confirms it. For every such block it builds a deposit account whose outgoing coins are the block’s deposits, and inserts a deposit sigil finalising it (see [Data structures](#data-structures)).

1. The recipient hands the depositor a 32-byte deposit address, one its wallet issued for this deposit (see [Deposits](#deposits)).
2. The depositor broadcasts a transaction with an output paying $\mathsf{BRIDGE\_SCRIPT}$ and an $\mathsf{OP\_RETURN}$ output carrying that address.
3. The transaction confirms in L1 block $n$, whose deposits enter the ledger in the L2 block at height $h$. From the ledger root $\ell$ at height $h-1$ and the block’s deposit outputs, consensus builds the deposit account state $\Sigma_{\mathsf{dep}}$. It places the deposit sigil first in the leaf for $h$, and the validator signs a root covering that leaf.
4. Someone rebuilds $\Sigma_{\mathsf{dep}}$ from $\ell$ and the block’s deposit outputs and obtains the deposit sigil’s publication proof from any full node or vRPC.
5. The recipient checks the deposit coin from them and credits it using $\mathsf{ReceiveDeposit}$.

Anyone can check a deposit coin from public data; the recipient needs its outpoint and address opening to recover and credit it. Full nodes recompute each deposit sigil from L1, detecting fabricated, inflated or omitted deposits. Anyone can also check that total credited deposits do not exceed payments to $\mathsf{BRIDGE\_SCRIPT}$.

### Withdrawal flow

A withdrawal is an ordinary payment whose recipient is a **withdrawal commitment** $w$ (see [Data structures](#data-structures)) to an L1 output script $s$ under a salt $r$. The bridge pays $s$ once the coin is finalised. Consensus and the account relations are unchanged.

1. The sender constructs the outgoing coin $(\mathsf{seed},w,v)$ with $\mathsf{Send}$. The transition binds $w$ into the outgoing leaf. The bridge checks its opening separately. It proceeds as in [Payment flow](#payment-flow) steps 1 to 3, obtaining $\pi_{\mathsf{prep}}$ and a receipt.
2. The sender hands the bridge the **claim**: the contents of the handoff of [Payment flow](#payment-flow) step 4, unencrypted, plus the opening $(s,r)$. It may then go offline.
3. The bridge checks the claim as a recipient checks a handoff. It also checks that $w$ opens to $(s,r)$, that $(s,v)$ meets its conditions (see [Bridge](#bridge)), and that the coin’s withdrawal key is not in its paid set. It returns a signed acknowledgement, which promises payment only on finalisation.
4. Once the sigil has $D$ L1 confirmations, the bridge checks the coin with its own publication proof, as a recipient would before $\mathsf{Receive}$ ([Payment flow](#payment-flow), step 7): it decides $\pi_{\mathsf{prep}}$ and checks the paths and the publication. It proves nothing.
5. The bridge records the withdrawal key as paid. It then pays $v$, less its fee, to $s$ from $\mathsf{BRIDGE\_SCRIPT}$, with an $\mathsf{OP\_RETURN}$ output carrying the key. The sender recognises the payout by the key.

If the wallet proves that a signed sigil has expired without publication, it can retry with the same withdrawal coin under a replacement sigil and give the bridge an updated claim with the new $\pi_{\mathsf{prep}}$ and the same withdrawal key. The wallet rolls back a withdrawal only when recovering an interrupted unsigned attempt (see [Signing and retries](#signing-and-retries)). A payout requires finalisation of the coin. The payout is public on L1, and the bridge learns the coin, the statement of $\pi_{\mathsf{prep}}$ and the withdrawal opening. A finalised withdrawal cannot be refunded, so the sender trusts the [bridge](#bridge) to pay it. Fees are not otherwise specified in this version.

#### Lightning payments

The implementation pays Lightning outside the withdrawal flow, through a payout
service: a party with a wallet of its own and a funded Lightning node. The
sender pays the service's standing payment request as an ordinary payment
([Payment flow](#payment-flow)), with the payout's instructions as the coin's
note ([Courier messages](#courier-messages)): a withdrawal id of its own, the
BOLT11 invoice or Lightning address, the amount, and a payment request of its
own for a refund. Once the service holds the
coin, preconfirmed, it pays the invoice (for an address, a fresh invoice of
exactly the amount on each attempt); if Lightning keeps failing it returns
the coin to the refund request. The sender trusts the service with the coins
in between, and calls the payment made only when the preimage the service
reports hashes to the invoice's payment hash. Nothing about Lightning is
committed on the ledger: implementation consensus version 22 removed the
Lightning withdrawal destination that version 12 had added, and its hash
domain `0x12` is retired. This retains the implementation's unbacked demo
issuance and stub recursive proofs; it establishes no audited backing or
security.

### Notation guide

The formal definitions below use the following notation. Ledger heights count L2 blocks unless explicitly labelled L1.

| Symbol or term | Meaning |
| --- | --- |
| $\sigma$, $\sigma'$ | Input and output account states of a transition |
| $\Sigma$ | The account state committed by a sigil |
| $\xi$ | A sigil: publication key, state commitment, sigil anchor and signature |
| $\xi_d$ | A sigil’s digest: its nullifier digest, commitment and anchor, without the signature |
| $\mathsf{cm}(\Sigma)$ | A hiding, binding commitment to the complete state |
| $\ell$; $h(\ell)$ | A ledger, the pair $(\ell.\mathsf{root},\ell.N)$ of its history tree’s root and leaf count; the height of its newest leaf, $\ell.N-1$ |
| Account anchor, $\Sigma.\mathsf{anchor}$ | Ledger through which the account’s current key is proven unpublished since its last finalisation, or its genesis; set by $\mathsf{Ratchet}$, moved by $\mathsf{Exclude}$ |
| Sigil anchor, $\xi.\mathsf{anchor}=\ell_t$ | The account’s anchor when it prepared the sigil, at height $t$. Consensus may accept the sigil only at heights $t+1$ through $t+A$. |
| Publication root, $\ell_{\mathsf{pub}}$ | Ledger whose newest block contains the sigil; also the time of the coins it finalises |
| $\pi_{\mathsf{prep}}$; $f$ | Prepare proof; its bit: $\mathsf{false}$ for a prepared sigil, $\mathsf{true}$ for a finalisation the account recorded |
| $\Pi_{\mathsf{pub}}$; tiles | Publication proof; window snapshots that show a key absent |
| $\pi_{\mathsf{hist}}$ | Prefix proof: one ledger’s history is a prefix of another’s |
| $R$, $N$; $i$ | Pending tree root and count; a zero-based coin index |
| $A$; $B$ | Maximum sigil-anchor age and nullifier uniqueness window, in L2 blocks; $A\le B$ |
| L1 confirmation height | Height of the Bitcoin block carrying a sigil or L2 batch; distinct from the ledger’s L2 height |

## Specification

The specification first defines the [data structures](#data-structures) used in payments, then the [ledger](#ledger) that records their finalisation. Read these definitions before the proof relations; return to the field descriptions and parameters as needed.

### Data structures

The definitions begin with the [hashes](#hashes) every structure is built from, then the [account](#account) and its [ID](#id), [addresses](#address) and [coins](#coin). These describe the private state and the value an account sends or receives. The [withdrawal commitment](#withdrawal-commitment) addresses a coin to an L1 payout script. The [sigil](#sigil), its [signature](#signature) and the [sigil bundle](#sigil-bundle) describe what is published.

The [deposit coin](#deposit-coin), [deposit account](#deposit-account) and [deposit sigil](#deposit-sigil) show how L1 deposits fit the same model. [Invoices and payment requests](#invoices-and-payment-requests) define what a recipient gives a payer, and [integer bounds](#integer-bounds) apply throughout the protocol.

#### Hashes

Every hash of the protocol is SHA3-256 in the MORPS proof system’s fresh-sponge format ([MORPS](morps.md#2-hash)), under a tag whose type says its family. A 136-byte rate block holds 128 payload bytes and an 8-byte side channel, which no payload byte reaches. Block 0’s side channel is the family’s byte, a payload under 128 bytes is zero-filled to 128, every later block’s side channel is zero, and the last block closes with FIPS 202’s padding. A digest is therefore stock SHA3-256 of those bytes, and a payload of $n$ bytes costs $\max(1,\lceil n/128\rceil)$ permutations.

* **Proven** hashes, side-channel byte $0x14$, are those a proof opens. Each is exactly one 128-byte block. A **record** $\mathsf{H}_K(x)$ lays its fields $x$ out from byte 0, zeros after them, and the kind word $\texttt{"SCSV"}\,\|\,0^3\,\|\,K$ at bytes 120–127. A **tree node** is the payload of its four 32-byte children in order, with no kind word.
* **Unproven** hashes, side-channel byte $0x17$, are every digest no proof opens: seed derivations, signing messages, receipts, mailboxes, identifiers and withdrawal commitments. Their payload is $\mathsf{len}(d)_{\mathrm{le64}}\,\|\,d$, and a protocol string’s $d$ opens with its own one-byte tag from the [tag registry](protocol.md#hashing). $\mathsf{H}$ with a leading tag byte, as in $\mathsf{H}(0x22\,\|\,\dots)$, denotes this hash.

The side-channel byte keeps the families apart, so the same 128 payload bytes hash differently as a record and as a string. Integers are little-endian unless a field says otherwise. The proven records are:

| Kind $K$ | Record | Fields, by byte offset |
| --- | --- | --- |
| $0x01$ | $\mathsf{H}_{\mathsf{LEDGER}}$, a signed ledger root | root 0–31, $N$ 32–39 |
| $0x02$ | $\mathsf{H}_{\mathsf{BLOCK}}$, a ledger leaf | window root 0–31, sigil root 32–63, height 64–71 |
| $0x03$ | $\mathsf{H}_{\mathsf{SIGIL}}$, a sigil-tree leaf | $\xi_d$ 0–31, public nonce 32–63, publisher 64–95 |
| $0x04$ | $\mathsf{H}_{\mathsf{GAP}}$, a gap leaf | key 0–31, next 32–63 |
| $0x05$ | $\mathsf{H}_{\mathsf{ACCOUNT}}$, the account commitment | keys 0–31, ledger 32–63, coins 64–95, blind 96–111 |
| $0x06$ | $\mathsf{H}_{\mathsf{KEYS}}$ | $\mathsf{id}$ 0–31, $\mathsf{nf}_{\mathsf{cur}}$ 32–63, $\mathsf{nf}_{\mathsf{next}}$ 64–95 |
| $0x07$ | $\mathsf{H}_{\mathsf{ACCOUNT\_LEDGER}}$ | $\mathsf{ledgerState}$ root 0–31, $\mathsf{anchor}$ root 32–63, finalisations root 64–95, and their counts 96–103, 104–111, 112–119 |
| $0x08$ | $\mathsf{H}_{\mathsf{ID}}$, an account ID | ledger root 0–31, $\mathsf{nf}_0$ 32–63, salt 64–95, ledger count 96–103 |
| $0x09$ | $\mathsf{H}_{\mathsf{ADDRESS}}$, an address | $\mathsf{id}$ 0–31, blind 32–63 |
| $0x0A$ | $\mathsf{H}_{\mathsf{OUT\_COIN}}$, an outgoing leaf | seed 0–31, recipient 32–63, value 64–71 |
| $0x0E$ | $\mathsf{H}_{\mathsf{COINS}}$ | received root 0–31, pending root 32–63, balance 64–71, received count 72–79, pending count 80–87 |
| $0x11$ | $\mathsf{H}_{\mathsf{SEND}}$, a coin ID | seed 0–31 |
| $0x12$ | $\mathsf{H}_{\mathsf{DEP}}$, a deposit coin's ID | seed 0–31 |
| $0x13$ | $\mathsf{H}_{\mathsf{XI}}$, a sigil digest $\xi_d$ | $\mathsf{nf}$ 0–31, $\mathsf{cm}$ 32–63, anchor root 64–95, anchor count 96–103 |
| $0x14$ | $\mathsf{H}_{\mathsf{PREP}}$, a prepared sigil | $\xi_d$ 0–31, $R$ 32–63, $N$ 64–71 |
| $0x16$ | $\mathsf{H}_{\mathsf{DEP\_NF}}$, a deposit account's nullifier | ledger root 0–31, ledger count 32–39 |
| $0x17$ | $\mathsf{H}_{\mathsf{FIN}}$, a finalisation | $R$ 0–31, $\ell_{\mathsf{pub}}$ root 32–63, $N$ 64–71, $\ell_{\mathsf{pub}}$ count 72–79 |

These byte values and layouts are consensus format.

#### Trees

Every tree is a fixed-depth 4-ary Merkle tree. A tree of depth $D$ has $4^D$ leaf positions, filled densely from index 0; leaf $i$ sits under digit $(i\gg 2k)\mathbin{\&}3$ at level $k+1$, least significant first. A node is the tree-node hash of its four children. An empty position at level $k$ is $Z_k$, with $Z_0=0^{32}$ and $Z_{k+1}$ the node of four $Z_k$. A path to a position is its index and three siblings at each level.

* An **append tree** binds its count: it is named by the pair $(\mathsf{root},N)$ of its root and leaf count, and holds fewer than $4^D$ leaves, so the position $N$ always exists. Appending needs its **frontier**, the path of position $N$, which is part of the state that holds the tree and is committed through its root. A **prefix proof** shows the tree of $N_1$ leaves a prefix of the tree of $N_2\ge N_1$: the paths of position $N_1$ in both, which agree left of the path and the older of which is empty right of it. A tree is a prefix of itself. The ledger’s history, an account’s pending tree and its finalisations are append trees.
* An **indexed tree** holds a set of 32-byte keys, ordered as byte strings, with sentinels $0^{32}$ and $1^{256}$. Its leaves are **gap leaves** $\mathsf{H}_{\mathsf{GAP}}(k\,\|\,k^+)$ in arrival order: leaf 0 is the sentinel gap $(0^{32},1^{256})$, and inserting $x$ rewrites the gap $(k,k^+)$ holding it to $(k,x)$ and appends $(x,k^+)$ at the next free index $n$. Absence of $x$ is one leaf with $k<x<k^+$. An insert is proven from the root by that leaf and the path of position $n$. It holds at most $4^D-2$ keys. The window and an account’s received set are indexed trees.
* A **sigil tree** is a plain tree of a block’s sigil leaves, in accepted order; its root does not bind its count.

| Tree | Depth | Positions |
| --- | --- | --- |
| Ledger history | $D_L=16$ | $4^{16}$ |
| Sigil tree | $D_S=8$ | $4^8$ |
| Window | $D_W=15$ | $4^{15}$ |
| Received set | $D_R=12$ | $4^{12}$ |
| Pending tree | $D_P=6$ | $4^6$ |
| Finalisations | $D_H=12$ | $4^{12}$ |

These depths are consensus limits (see [Consensus rules](#consensus-rules)). An account transition that would exceed a tree is refused.

#### Account

The plaintext account state is not published on-chain. A hiding, binding commitment to the complete account state is published as part of its sigil. Commitment openings, including blinding randomness, remain private.

The account fields are grouped below.

**Identity and keys**

| Field | Meaning |
| --- | --- |
| $\mathsf{id}$ | Long-lived account identifier. |
| $\mathsf{nf}_{\mathsf{cur}}$ | Digest of the ephemeral publication key used for the account’s next finalisation. |
| $\mathsf{nf}_{\mathsf{next}}$ | Digest of the ephemeral public key that becomes the publication key after the next successful finalisation. |

The state represents each publication key by its **nullifier digest** $\mathsf{nf}=\mathsf{H}_{\mathsf{nf}}(P)=\mathsf{H}(0x29\,\|\,P)$, an unproven hash of its x-only bytes. The client keeps the keys and supplies their digests to the account relations. The relations use the digest bytes directly. They neither open $\mathsf{H}_{\mathsf{nf}}$ nor establish that a digest has a key preimage. For a signed sigil, [consensus](#consensus-rules) computes the digest from its verified publication key. Every client-generated key must be unpredictable to anyone without the client’s secrets and unique to one rotation index of one account. The client may sample it at random or derive it deterministically from its seed, as described under [Genesis key generation](#genesis-key-generation). These are client requirements. Exclusion prevents competing finalisations under a digest from the same account anchor. A publication before a later anchor falls outside that exclusion interval. A client whose keys others can predict lets them link its sigils on the DA layer.

**Ledgers**

| Field | Meaning |
| --- | --- |
| $\mathsf{anchor}$ | Ledger through which $\mathsf{nf}_{\mathsf{cur}}$ is proven unpublished since the account’s last finalisation. $\mathsf{Ratchet}$ sets it to the publication ledger, and $\mathsf{Exclude}$ moves it forward. Before the first finalisation, it starts at the ledger bound by $\mathsf{id}$. |
| $\mathsf{ledgerState}$ | Latest ledger incorporated into the account’s proved state. |
| $\mathsf{finalisations}$ | Append tree of the account’s finalisations, one leaf a $\mathsf{Ratchet}$, named by its root and count $F$. |

A ledger is held as the pair $(\mathsf{root},N)$ of its history tree. The 32-byte ledger root that validators sign, and that sigils, coins and receipts carry, is $\mathsf{H}_{\mathsf{LEDGER}}(\mathsf{root}\,\|\,N)$ of that pair.

**Balance and coins**

| Field | Meaning |
| --- | --- |
| $\mathsf{balance}$ | Integer balance, bounded by $\mathsf{MAX\_MONEY}$. |
| $\mathsf{receivedCoins}$ | Indexed tree of the IDs of the coins received, in arrival order, named by its root and its next free index $n$; empty, it holds the sentinel alone, $n=1$. |
| $\mathsf{pending}$ | Append tree of the outgoing leaves sent since the last finalisation, in sending order, fillers included, named by its root $R$ and count $N$. |

The commitment to a state is

$$
\begin{aligned}
\mathsf{cm}(\sigma)&=\mathsf{H}_{\mathsf{ACCOUNT}}(\mathsf{keys}\,\|\,\mathsf{ledger}\,\|\,\mathsf{coins}\,\|\,\beta),\\
\mathsf{keys}&=\mathsf{H}_{\mathsf{KEYS}}(\mathsf{id}\,\|\,\mathsf{nf}_{\mathsf{cur}}\,\|\,\mathsf{nf}_{\mathsf{next}}),\\
\mathsf{ledger}&=\mathsf{H}_{\mathsf{ACCOUNT\_LEDGER}}(\mathsf{ledgerState}\,\|\,\mathsf{anchor}\,\|\,\mathsf{finalisations}),\\
\mathsf{coins}&=\mathsf{H}_{\mathsf{COINS}}(\mathsf{receivedCoins}\,\|\,R\,\|\,\mathsf{balance}\,\|\,n\,\|\,N),
\end{aligned}
$$

with the field offsets of [Hashes](#hashes) and $\beta$ a 16-byte blind. The trees’ frontiers and contents are not part of the commitment; the client keeps them to append, insert and open leaves. An outgoing leaf never changes after it is appended.

A **finalisation** is the leaf $\mathsf{H}_{\mathsf{FIN}}(R\,\|\,\ell_{\mathsf{pub}}\,\|\,N)$: the pending tree a sigil finalised and the ledger it was published in. A sent coin is **finalised** once a sigil committing to a state whose pending tree contains it is published as the first publication of its key after the account’s last finalisation. $\mathsf{Ratchet}$ then appends that finalisation to $\mathsf{finalisations}$ and empties the pending tree, so every coin the account ever finalised lies in exactly one finalisation’s pending tree. That is what a [coin](#4-coins) shows, from the prepare proof’s statement.

<a id="anchor-prefix-invariant"></a>

Every valid account state also satisfies the **anchor invariant**: $\mathsf{nf}_{\mathsf{cur}}$ is absent from every block after the account’s last finalisation, or its genesis ledger, through $h(\mathsf{anchor})$, and $\mathsf{anchor}$ is a prefix of $\mathsf{ledgerState}$. By induction over the [account transitions](#account-transitions), $\mathsf{Genesis}$ sets both ledgers to the same root, $\mathsf{Ratchet}$ sets both to the publication root, $\mathsf{Exclude}$ moves $\mathsf{anchor}$ to a ledger it proves free of the key and $\mathsf{ledgerState}$ to the newer of that ledger and itself, and $\mathsf{Send}$ and $\mathsf{Receive}$ preserve $\mathsf{anchor}$ and either preserve $\mathsf{ledgerState}$ or replace it with a root it is a prefix of. The account anchor therefore lies in the history of every root that extends $\mathsf{ledgerState}$, and its height $h(\mathsf{anchor})$ is a height in that history.

#### ID

An account ID is:

$$
\mathsf{id}=\mathsf{H}_{\mathsf{ID}}(\ell.\mathsf{root}\,\|\,\mathsf{nf}_0\,\|\,\mathsf{salt}\,\|\,\ell.N),
$$

a proven record. Here, $\ell$ is the ledger at which the account is created, $\mathsf{nf}_0$ is its first nullifier digest, and $\mathsf{salt}$ is a secret. The client computes $\mathsf{nf}_0=\mathsf{H}_{\mathsf{nf}}(P)$ from its genesis publication key $P$.

The ID binds the account’s first nullifier digest to a point in ledger history. The salt prevents recovering the ID from the published key and the public ledger roots.

#### Address

An address is a hiding, binding commitment to an account ID, the **blinded ID**:

$$
\mathsf{addr}=b=\mathsf{H}_{\mathsf{bid}}(\mathsf{id},r)=\mathsf{H}_{\mathsf{ADDRESS}}(\mathsf{id}\,\|\,r),
$$

a proven record, where $r$ is secret blinding randomness. Multiple diversified addresses may commit to the same ID using different blinding randomness. An address is 32 bytes. It is what a coin pays.

A wallet pairs each address with a **mailbox key** $Q$, a BIP340 public key whose secret the recipient holds. The pair $(Q,b)$ is the address’s **mailbox opening**, and

$$
\mathsf{mailbox}=\mathsf{H}_{\mathsf{addr}}(Q,b)
$$

names the address’s mailbox at a courier, where $\mathsf{H}_{\mathsf{addr}}$ is a domain-separated hash. Anyone who holds the opening can recompute the mailbox and verify that it commits to $Q$. A BIP340 signature under $Q$ authenticates control of the key. A repeated $Q$ can link openings, as described in [Mailbox keys](#mailbox-keys). The mailbox key belongs to the wallet and the courier: it is not part of the account state, and no relation reads it. Only the signed request or contact card that carries both binds $Q$ to $b$.

To receive a coin, the recipient proves that the coin’s address opens to the receiving account’s ID: one hash evaluation.

#### Coin

A coin contains:

* **$\mathsf{seed}$**: A 32-byte value the sender chooses, which makes the coin unique.
* **$\mathsf{recipient}$**: The recipient’s address, or a withdrawal commitment.
* **$\mathsf{value}$**: An integer amount in satoshis, bounded by $\mathsf{MAX\_MONEY}$. Zero is permitted.
* **$\mathsf{anchor}$**: The coin’s **time**: the ledger the sigil that finalised it was published in, which the coin’s check establishes.

The immutable outgoing leaf of a coin, in an account’s or a deposit account’s pending tree, is $\mathsf{H}_{\mathsf{OUT\_COIN}}(\mathsf{seed}\,\|\,\mathsf{recipient}\,\|\,\mathsf{value})$. It has no anchor. A **filler** is a coin with value 0 and recipient $0^{32}$; no address is zero, so no account receives one.

The seed is what makes each coin unique: two payments of equal terms differ only in their seeds. The coin’s **ID**, which its receiver records once as replay protection, is a hash of the seed alone: $\mathsf{coinID}=\mathsf{H}_{\mathsf{SEND}}(\mathsf{seed})$ for a sent coin and $\mathsf{H}_{\mathsf{DEP}}(\mathsf{seed})$ for a [deposit coin](#deposit-coin). The two kinds keep the IDs apart: no seed a sender picks gives a sent coin a deposit’s ID. No relation constrains the seed. An honest wallet derives it from its state, a filler’s as a payment’s, so that it never repeats one and a filler’s leaf looks like any other:

$$
\begin{aligned}
d &= \mathsf{H}(0x21\,\|\,\sigma.\mathsf{id}\,\|\,\sigma.\mathsf{balance}_{\mathrm{le64}}\,\|\,\sigma.\mathsf{nf}_{\mathsf{cur}}),\\
\mathsf{seed} &= \mathsf{H}(0x22\,\|\,d\,\|\,i_{\mathrm{be64}}\,\|\,\mathsf{recipient}\,\|\,\mathsf{value}_{\mathrm{le64}}),
\end{aligned}
$$

where $\sigma$ is the state before the $\mathsf{Send}$ and $i$ the coin’s index in the pending tree; $d$ changes with the key at every finalisation, and $i$ tells apart the coins sent under one key. Consensus derives a deposit coin’s seed from its outpoint, $\mathsf{depSeed}$. Since the seed is free, whoever knows a coin’s seed before it is received, its sender or anyone the coin was handed to, can make it unreceivable: it first pays the same recipient another coin with that seed, even of value 0, and the receiver then refuses the real coin’s ID as already recorded. This is accepted as wallet policy, for sender and recipient to settle between them. Nobody else can do it, since a membership path shows other leaves only as hashes, never their seeds.

Every coin lies in exactly one pending tree, and one sigil finalises it. Its time is that sigil’s publication ledger, whether the coin is shown through the prepared sigil or, after the sender’s $\mathsf{Ratchet}$, through the finalisation it recorded. The receiver records the time, but replay protection uses only $\mathsf{coinID}$.

#### Withdrawal commitment

A **withdrawal commitment** $w=\mathsf{H}_{\mathsf{wd}}(\mathsf{len}(s)\,\|\,s\,\|\,r)=\mathsf{H}(0x0e\,\|\,\mathsf{len}(s)_{\mathrm{le16}}\,\|\,s\,\|\,r)$ is a hiding, binding commitment to a raw L1 output script $s$, using a uniformly random 32-byte salt $r$. It replaces an address in the coin’s $\mathsf{recipient}$ field. It is an unproven hash and an address a proven record, so the [families](#hashes) keep a value from opening as both.

The **withdrawal key** is $\mathsf{H}(0x0f\,\|\,\mathsf{seed}\,\|\,\mathsf{recipient}\,\|\,\mathsf{value}_{\mathrm{le64}})$. It hashes the outgoing leaf’s fields under a dedicated label. The binding commitment $w$ fixes the script. Debits with the same commitment and amount have distinct withdrawal keys whenever their seeds differ, as the wallet’s derivation makes them.

The bridge records paid coins under this key. A replacement handoff or a later proof of the same immutable leaf has the same key, so the bridge pays the debit at most once.

#### Sigil

A sigil $\xi$ commits to an account state $\Sigma$ and contains:

* **$\mathsf{nullifier}$**: The publication key, whose digest is $\Sigma.\mathsf{nf}_{\mathsf{cur}}$.
* **$\mathsf{cm}$**: The hiding, binding commitment $\mathsf{cm}(\Sigma)$.
* **$\mathsf{anchor}$**: A recent ledger root satisfying the anchor-age rule ($A$, see [Parameters](#parameters)): the signed root of $\Sigma.\mathsf{anchor}$.
* **$\mathsf{sig}$**: A Schnorr signature by the $\mathsf{nullifier}$ key over the account commitment and sigil anchor.

The publication key’s digest was stored as $\mathsf{nf}_{\mathsf{next}}$ in the previous finalised state. For the first signed publication it is the digest bound by the account ID at Genesis. A deposit sigil carries the deposit account’s nullifier digest and has no publication key or signature.

A proof names a sigil by its **digest**, without the signature:

$$
\xi_d=\mathsf{H}_{\mathsf{XI}}(\mathsf{nf}\,\|\,\mathsf{cm}\,\|\,\ell_t),
$$

where $\mathsf{nf}=\mathsf{H}_{\mathsf{nf}}(\xi.\mathsf{nullifier})$ and $\ell_t$ is the ledger whose signed root is $\xi.\mathsf{anchor}$. Consensus computes it at acceptance, opening the anchor against its own history. Two sigils with one digest are the same finalisation of the same state, and only the key’s holder can sign either.

The sigil anchor and the account anchor are one ledger when the sigil is prepared: the account signs at its own anchor, after catching up. They serve different purposes:

* The **sigil anchor** limits when consensus may accept a signed publication.
* The **account anchor** ends the interval over which the account has proven its key unpublished.

#### Signature

Sigils use BIP340 signatures:

$$
\mathsf{sig}=(R,s).
$$

Here, $R$ denotes the BIP340 nonce-point encoding. The signed message canonically encodes the account commitment and sigil anchor, with a protocol-specific domain separator.

Consensus verifies the signature of every published sigil other than the deposit sigil, whose leaf has zeros in place of $R$ and $\mathsf{publisher}$ (see [Deposit sigil](#deposit-sigil)). The $\mathsf{sigilRoot}$ leaf of an accepted sigil is

$$
\mathsf{H}_{\mathsf{SIGIL}}(\xi_d\,\|\,R\,\|\,\mathsf{publisher}),
$$

which binds its $\mathsf{nullifier}$, $\mathsf{cm}$ and $\mathsf{anchor}$ through $\xi_d$, the nonce $R$ and the publisher’s key, but not the response $s$, which publishers aggregate away (see [Publisher](#publisher)). The first four are the **leaf-bound fields**. Wherever a publication proof is said to open the exact sigil, it opens a leaf with the same leaf-bound fields. A proof opens the leaf at $\xi_d$, and takes $R$ and the publisher as free witness.

No relation verifies a sigil’s signature. For a given key, message and $R$ exactly one $s$ is valid, so $s$ adds nothing the leaf-bound fields do not determine. Consensus accepts a leaf only after verifying the account’s signature, alone or within an aggregate. A sigil whose leaf-bound fields are published therefore differs from the signed one at most in an invalid $s$, which no relation reads. The full signature is verified by the publisher on admission. A [receipt](#receipt) covers it, so a party that checks a receipt for $\xi$ holds the publisher’s promise for that exact signature. A party that runs a relation over a publication first matches its signed sigil to the leaf, signature included, so a different $s$ cannot open the same leaf for it.

#### Receipt

A receipt for a sigil $\xi$ is a BIP340 signature by the receipt key $K$ (see [Preconfirmations](#preconfirmations)) over

$$
\mathsf{H}_{\mathsf{rcpt}}(K,\ \xi.\mathsf{nullifier},\ \xi.\mathsf{cm},\ \xi.\mathsf{anchor},\ \xi.\mathsf{sig}),
$$

with a protocol-specific domain separator. $K$ also signs bundles under L1 sequencing, or ledger roots and L2 blocks under validator sequencing, so the separator must differ from each of theirs. A receipt can never be read as a signed bundle, a signed root or a signed block, nor any of those as a receipt. Binding $K$ prevents a receipt from being attributed to another signer. The message does not name the [network identity](#parameters) directly. It binds the sigil’s anchor, a ledger root, and every ledger root belongs to one network (see [Ledger accumulator](#ledger-accumulator)), so a receipt is a promise on that network only. Whoever relies on a receipt must therefore know its anchor to be a root of their own network: a sender’s live sigil carries an anchor the sender authenticated, and a recipient authenticates it (see the wallet’s [confirmation checks](#confirmations-1)).

#### Sigil bundle

A sigil bundle contains sigils annotated with the address of the publisher that submitted them to the DA layer.

#### Deposit coin

A **deposit output** is an output paying $\mathsf{BRIDGE\_SCRIPT}$ in an L1 transaction that carries a well-formed $\mathsf{OP\_RETURN}$. Well-formed means exactly one $\mathsf{OP\_RETURN}$ output whose data is a single 32-byte push: an address committing to the recipient’s account ID. An output paying $\mathsf{BRIDGE\_SCRIPT}$ in a transaction without one is not a deposit output, and its funds cannot be credited.

Each deposit output at outpoint $(\mathsf{txid},\mathsf{vout})$, of $\mathsf{value}$ satoshis, becomes the **deposit coin** with leaf

$$
\mathsf{H}_{\mathsf{OUT\_COIN}}(\mathsf{seed}\,\|\,\mathsf{recipient}\,\|\,\mathsf{value})
\quad\text{with}\quad
(\mathsf{seed},\mathsf{recipient})=(\mathsf{depSeed}(\mathsf{txid},\mathsf{vout}),\ \mathsf{address}),
$$

and ID $\mathsf{H}_{\mathsf{DEP}}(\mathsf{seed})$. The seed $\mathsf{depSeed}$ is the unproven [hash](#hashes) over a 37-byte preimage:

$$
\mathsf{depSeed}(\mathsf{txid},\mathsf{vout})=\mathsf{H}(0x30\,\|\,\mathsf{txid}\,\|\,\mathsf{vout}_{\mathrm{le32}}).
$$

$\mathsf{txid}$ is the transaction’s 32-byte hash in Bitcoin’s internal byte order, the order an outpoint serialises it in and the reverse of its usual hex display. $\mathsf{vout}$ is the output index as an unsigned 32-bit little-endian integer, as in an outpoint. For the genesis coinbase transaction, $\mathsf{txid}$ displayed as `4a5e1e4b…7afdeda33b`, $\mathsf{depSeed}$ is `1aba085994c9fa314e87312f92b4548901c78965ff9d7bb59c0657fc5d68cd97` for $\mathsf{vout}=0$ and `c01a987e68a278ba8c71a3d3ddd3c47edd2e04c63a94c0dff0c4c4f97e4fb78b` for $\mathsf{vout}=1$; the second fixes the byte order of $\mathsf{vout}$. The label $0x30$ is reserved for deposit seeds in the [tag registry](protocol.md#hashing). No relation reads how the seed was derived: the coin’s leaf, which consensus commits, carries it. Distinct outpoints give distinct seeds, hence distinct IDs, and the kind of $\mathsf{H}_{\mathsf{DEP}}$ keeps them apart from every sent coin’s $\mathsf{H}_{\mathsf{SEND}}$. The leaf has the same form as an account’s outgoing leaf. The deposit coins of an L1 block are ordered by (transaction index, $\mathsf{vout}$).

#### Deposit account

Consider an L1 block with at least one deposit output, whose deposits enter the ledger in the L2 block at height $h$. Let $\ell$ be the ledger root at height $h-1$. That L2 block is the one derived from the L1 block; deposits are defined under L1 sequencing only (see [Future work](#future-work)), apart from the [genesis deposit](#genesis-deposit), which both modes carry. The block’s **deposit account state** $\Sigma_{\mathsf{dep}}$ is a function of $\ell$ and the block’s deposit outputs alone:

* $\mathsf{nf}_{\mathsf{cur}}:=\mathsf{nf}_{\mathsf{dep}}(\ell)=\mathsf{H}_{\mathsf{DEP\_NF}}(\ell.\mathsf{root}\,\|\,\ell.N)$, a proven record. Consensus and $\mathsf{ReceiveDeposit}$ both compute it from $\ell$. Its separation from signed publications is enforced at [sigil admission](#deposit-sigil).
* $\mathsf{nf}_{\mathsf{next}}:=0^{32}$. The account is never ratcheted, so it is unused.
* $\mathsf{id}:=\mathsf{H}_{\mathsf{ID}}(\ell.\mathsf{root}\,\|\,\mathsf{nf}_{\mathsf{cur}}\,\|\,0^{32}\,\|\,\ell.N)$: the salt is zero.
* $\mathsf{anchor}:=\mathsf{ledgerState}:=\ell$.
* $\mathsf{balance}:=0$, $\mathsf{receivedCoins}$ and $\mathsf{finalisations}$ empty.
* $\mathsf{pending}$ contains the block’s deposit coins in order, with $N$ their number, at most $4^{D_P}$. A deposit account is never appended to, so its tree may fill every position.

Its commitment $\mathsf{cm}(\Sigma_{\mathsf{dep}})$ uses a zero blinding, so every party computes the same value. The account hides nothing, and anyone can check its coins. It has no account proof and needs none, since it is never the input of a transition. A receiver establishes it through the deposit sigil instead (see [Deposit coins](#deposit-coin-proof)).

The rule for L1 blocks with more than 4,096 qualifying deposit outputs is [future work](#future-work).

#### Deposit sigil

Consensus finalises the deposit account by inserting the **deposit sigil**

$$
\xi_{\mathsf{dep}}=\mathsf{H}_{\mathsf{XI}}(\mathsf{nf}_{\mathsf{dep}}(\ell)\,\|\,\mathsf{cm}(\Sigma_{\mathsf{dep}})\,\|\,\ell.\mathsf{root}\,\|\,\ell.N)
$$

as the first accepted sigil of block $h$, with leaf $\mathsf{H}_{\mathsf{SIGIL}}(\xi_{\mathsf{dep}}\,\|\,0^{32}\,\|\,0^{32})$: it has no signature and no publisher, and each absent field is 32 zero bytes. Consensus produces it from the L1 block, and every full node recomputes it. Its anchor is the root at height $h-1$, so it satisfies the anchor-age rule. Its nullifier is specific to $\ell$. Matching it with another deposit anchor or with a signed sigil requires a hash collision. For a signed sigil, consensus verifies the signature under the supplied key and computes $\mathsf{H}_{\mathsf{nf}}$ from that key in the unproven family. An account witness may contain the same digest bytes as a deposit nullifier. That equality alone supplies neither an admissible signed sigil nor an opening of the deposit sigil’s commitment.

#### Genesis deposit

A network may be configured with one **genesis deposit**, a coin of $\mathsf{amount}$ paying a $\mathsf{recipient}$ address, which funds a faucet. It is a deposit account and sigil as above with $\ell=\ell_0$, the genesis ledger, and one coin, whose seed is $\mathsf{depSeed}$ with the network identity in place of the txid and output 0,

$$
\mathsf{seed}=\mathsf{H}(0x30\,\|\,\mathsf{net}\,\|\,0_{\mathrm{le32}}),
$$

which no real outpoint's seed equals in practice. Its deposit sigil leads block 1, the block after the genesis leaf. Under validator sequencing block 1 is the deposit sigil alone, block 1 of the validator's numbering, built when a node starts its ledger, and published sigils start in block 2. Under L1 sequencing the deposit sigil leads the first DA block a node scans, ahead of the sigils that block's bundles have accepted: the network starts wherever its launching node first scanned, and a node that joins later is given that DA height as its scan start height. Either way every full node builds the deposit sigil from its configuration, so no DA payload carries it.

The genesis deposit is consensus configuration that every node reads, but it is not part of the [network identity](#parameters): the recipient is an address of an account bound to $\ell_0$, which the identity fixes, so the identity cannot name it. It is bound into the ledger instead: a node configured with another genesis deposit computes another block 1, hence other roots, and the validator's signed roots expose the mismatch. The recipient's account is an ordinary one, created by $\mathsf{Genesis}$ at $\ell_0$ before the network starts, and credits the coin with [ReceiveDeposit](#6-receive-deposit). The deposit, its recipient and its amount are public, as every deposit is.

#### Invoices and payment requests

Invoices follow [Taproot Asset addresses](https://github.com/bitcoin/bips/pull/1489) as a [bech32m](https://github.com/bitcoin/bips/blob/master/bip-0350.mediawiki) string whose human-readable part names the chain family:
- `scsv` (mainnet)
- `tscsv` (test networks)
- `rscsv` (a local, in-memory ledger)

The data part is a [TLV](https://github.com/lightning/bolts/blob/master/01-messaging.md#type-length-value-format) stream, where each record is `type ‖ length ‖ value` with type and length in Lightning's [BigSize](https://github.com/lightning/bolts/blob/master/01-messaging.md#fundamental-types).

| Type | Field | Value |
|---|---|---|
| 0 | version | `u8`, required, `1` |
| 2 | address | 64 bytes, required: the mailbox opening $Q\,\|\,b$ of the payee's diversified address, $Q$ x-only; the payer pays $b$ and posts the handoff to the mailbox $\mathsf{H}_{\mathsf{addr}}(Q,b)$ |
| 3 | courier | optional UTF-8 URL with no userinfo, query or fragment, `https` or, for a loopback host only, `http`, in the form of a courier’s public URL (lowercase, no default port, a path of unreserved characters with no empty or dot segments), since mailbox signatures cover its origin and path as written: where the payer delivers [courier messages](#courier-messages) |
| 5 | amount | optional `u64` big-endian; absent means the payer chooses |
| 7 | memo | optional UTF-8 |
| 8 | nonce | 16 bytes, required, random: tells two otherwise equal requests apart |
| 9 | card | optional, empty: the request is a contact card (below), which names no amount or memo (types 5 and 7 absent) |
| 10 | signature | 64 bytes, required: BIP340 signature by the key $Q$ of the address in type 2 |
| 12 | deployment | 32 bytes, required: the deployment's full `NetworkId` |
| 14 | kem | 1184 bytes: the ML-KEM-768 encapsulation key $\mathsf{ek}$ of the address in type 2 (see [Mailbox keys](#mailbox-keys)); every contact card carries it, and a wallet takes no card without it; a record of another length is malformed |

Types appear in strictly increasing order, once each.

An unknown even type is refused and an unknown odd type skipped, so later versions can add optional fields.

Requests may contain up to 1023 characters, bech32m's limit, and one with a type 14 record up to 1901 more, the length of that record (2924 in all; a card with its key is about 2260). Exceeding 90 characters slightly reduces the checksum guarantees, and past 1023 the checksum no longer guarantees to detect any given number of errors; the signature covers every record, so a damaged request is refused all the same.

Before debiting, the payer verifies the signature and requires the chain family and signed `NetworkId` to match the deployment configured in its wallet. It refuses version 0 requests. A recipient reissues older invoices and cards on the current deployment. A bare 32-byte address is not a request: it carries no mailbox key, so the payer could neither check who made it nor encrypt the handoff. Parties share an address only as its mailbox opening, in a request or a contact card; a deposit address, which the depositor writes to L1, is the one exception.

Without a courier, the payer delivers the coin handoff directly, sealed as on a courier. A payee that runs the courier it names, or names one unique to a payer, learns that payer’s network origin whenever it delivers.

**Signed requests.** Every request is signed by the key $Q$ of the address it pays, over

$$
\mathsf{H}_{\mathsf{req}}(s),
$$

where $\mathsf{H}_{\mathsf{req}}$ is a domain-separated hash and $s$ is the request’s network human-readable part, length-prefixed, followed by the bytes of its records in order with the signature record left out. $s$ covers the network’s human-readable part and every other record as received, including the deployment ID and unknown odd records. A request whose signature does not verify is refused. The signed hash $\mathsf{H}_{\mathsf{req}}(s)$ also names the request: it is the **request hash**, and the nonce makes it differ between requests that are otherwise the same.

The signature shows that the holder of the mailbox key $Q$ made the request with exactly its fields: nobody can change its courier, amount or memo without that key, so a party that learnt a request cannot route its handoff to a courier of its own. It does not show ownership of the paid address $b$: anyone can pair $b$ with a key $Q'$ of their own and sign a valid request whose handoff goes to the mailbox $\mathsf{H}_{\mathsf{addr}}(Q',b)$ (see [Mailbox keys](#mailbox-keys)). A payer therefore trusts a request for who sent it, and a wallet names a payee by the request's mailbox, never by $b$ alone. The signature names no sender. A request one contact sends another travels in an authenticated [courier message](#courier-messages), which proves its sender to the payer alone.

#### Integer bounds

* $\mathsf{MAX\_MONEY}$: The maximum amount in satoshis that an account's balance can contain.
* **Amounts**: Unsigned 64-bit integers, additionally constrained to $[0,\mathsf{MAX\_MONEY}]$.
* **Tree counts and indices**: Unsigned 64-bit integers, bounded by the tree’s positions (see [Trees](#trees)).

Balance arithmetic is integer arithmetic without modular wraparound. Every output balance is range-checked. These bounds do not replace bridge issuance accounting.

### Ledger

The ledger is defined from its [blocks](#blocks) upward: the [accumulator](#ledger-accumulator) commits to their history, the [consensus rules](#consensus-rules) determine which sigils enter it, and the [parameters](#parameters) set the acceptance and retention windows. Read them in this order to understand the roots used by the relations.

#### Blocks

The ledger is an append-only sequence of L2 blocks (see [L2 blocks and sequencing](#l2-blocks-and-sequencing)). Each block contains its accepted sigils, led by a deposit sigil if it carries the deposits of an L1 block. Consensus enforces nullifier uniqueness over the $B$-block window (see [Parameters](#parameters)).

#### Ledger accumulator

Consensus maintains the **history**, an append [tree](#trees) of depth $D_L$ with one leaf per Shielded CSV block. A ledger $\ell$ is the pair of its root and leaf count $N$, and its signed root is $\mathsf{H}_{\mathsf{LEDGER}}(\ell.\mathsf{root}\,\|\,\ell.N)$.

Each leaf is:

$$
\mathsf{H}_{\mathsf{BLOCK}}(
\mathsf{windowRoot}
\parallel
\mathsf{sigilRoot}
\parallel
\mathsf{daBlockHeight}
).
$$

* $\mathsf{daBlockHeight}$ is the block’s height. Under L1 sequencing, it is the height of the DA block carrying the accepted sigils. It therefore increases from one L2 block to the next, not necessarily by one. Under validator sequencing, it is the block’s ordinal (see [L2 blocks and sequencing](#l2-blocks-and-sequencing)).
* $\mathsf{windowRoot}$ is the root of the **window** after the block: an indexed tree of depth $D_W$ keyed by the nullifier digests of the sigils in the most recent $B$ Shielded CSV blocks, this one included. It is built by inserting those blocks’ nullifier digests into an empty tree, oldest block first and each block’s in accepted order. A proof of absence takes the gap leaf’s position as witness, so the order is invisible to it.
* $\mathsf{sigilRoot}$ is the root of the block’s sigil tree, of depth $D_S$, whose leaves are its accepted sigils in order, the deposit sigil first. Each published sigil is recorded there together with the key of the publisher that submitted it, so the ledger says who published every published sigil it accepted.

The Shielded CSV height is the leaf’s zero-based index, also called the block’s ordinal. $h(\ell)=\ell.N-1$.

The history starts with a genesis leaf at height $0,$ containing no sigils. Where a block’s leaf has its sigil root, the genesis leaf has the network identity $\mathsf{net}$ (see [Parameters](#parameters)):

$$
\mathsf{H}_{\mathsf{BLOCK}}(
\mathsf{emptyWindowRoot}
\parallel
\mathsf{net}
\parallel
0
).
$$

A network identity is an unproven hash and a sigil root a proven node, so the genesis leaf is no block’s leaf. Every ledger root commits to the genesis leaf, so two networks with different identities have no root in common. An account ID, a sigil’s anchor, a coin’s time and every proof bind a ledger, and therefore belong to one network.

#### Consensus rules

Let $h(\ell)$ denote the height of the newest leaf of ledger $\ell$. The window at height $n$ contains the nullifier digests of blocks $(n-B,n].$ When validating a sigil in block $n$, consensus rejects its nullifier if it appears in a prior block in that interval or in an earlier accepted sigil in block $n$. Candidate sigils are processed in a deterministic order, the deposit sigil, if any, first. Under L1 sequencing the order is the one fixed for the DA block. Under validator sequencing it is the order the validator’s L2 block lists them. Only accepted sigils enter $\mathsf{sigilRoot}$ and the nullifier set. Consensus accepts a published sigil only with a valid signature. The deposit sigil, which it constructs itself, is the only unsigned one (see [Deposit sigil](#deposit-sigil)).

Consensus accepts published sigils only from the deployment’s publisher (see [Parameters](#parameters)). Under L1 sequencing, it reads only bundles signed by the publisher key and ignores every other bundle. The DA layer is open, so without this rule anyone could publish sigils directly. The [publisher](#publisher)’s receipts depend on it in two ways:

* A receipt promises that consensus will accept the sigil. The publisher can keep that promise only if no published sigil can reach the ledger without passing through it.
* A different sigil published under a receipted sigil’s nullifier while the receipt is live, in the blocks $(a,a+A]$ after its anchor height $a$, shows that the publisher broke its promise (see [Security considerations](#security-considerations)). A later one shows nothing by itself: the receipted sigil may have been accepted first, or the promise broken already by its absence. If senders could publish directly, the sender could have posted that sigil itself.

Under validator sequencing, consensus reads only L2 blocks the validator signed. The validator’s signature covers the network identity, the block’s height, its sigils and the ledger root after it, so a block counts only on the network the validator signed it for, at the height and with the contents the validator gave it. Under this mode the validator is the publisher: a block carries its sigils in the canonical encoding of a bundle’s sigils, with no publisher key or signature, and consensus attributes them to the validator key.

In both modes the rule concerns published sigils. A deposit sigil enters its block without a publisher, since consensus builds it from L1.

A ledger-history proof, the history’s prefix proof, establishes that one ledger is a prefix of another. Prefix proofs may be reflexive: a ledger is a prefix of itself.

The tree depths are consensus limits. Consensus accepts into block $n$ at most as many sigils as its sigil tree has positions, $4^{D_S}$, and as the window has room for once the block leaving it is removed, $4^{D_W}-2$ keys in all; a sigil past them is refused. Once the history holds $4^{D_L}-1$ leaves it accepts no further block. A validator-sequenced block also holds at most 65,535 sigils, the bound of its encoding.

#### Parameters

* **Sequencing mode**: L1 sequencing or validator sequencing (see [L2 blocks and sequencing](#l2-blocks-and-sequencing)), fixed per deployment as a consensus parameter.
* **Protocol version**: A number naming the consensus rules and encodings a deployment runs. A change to either takes a new version.
* **DA identifier** $\mathsf{daId}$: On Bitcoin, the **DA marker** is a configured hex string encoding a whole-byte txid prefix. A transaction is a candidate for a published sigil bundle or validator batch only if its txid, in standard display byte order, starts with the decoded prefix. An empty marker matches every txid. A matching transaction must still carry a publication that passes the consensus checks for its sequencing mode.

  For network identity derivation, encode the marker as its configured UTF-8 text preceded by its byte length as a 32-bit little-endian integer. For example, `5c05` and `5C05` match the same txids and derive different network identities.
* **Network identity** $\mathsf{net}$: Names one ledger history:

  $$
  \mathsf{net}=\mathsf{H}_{\mathsf{net}}(\mathsf{version},\ A,\ B,\ \mathsf{mode},\ \mathsf{daId},\ P_{\mathsf{pub}},\ P_{\mathsf{seq}},\ \mathsf{nonce}),
  $$

  a domain-separated hash of the protocol version, $A$ and $B$, the sequencing mode, the DA identifier, the publisher key $P_{\mathsf{pub}}$, the sequencer’s key $P_{\mathsf{seq}}$ and a 32-byte $\mathsf{nonce}$, which a new chain draws at random so that two chains of the same rules and keys are distinct networks. The sequencer’s key is the validator key under validator sequencing, where the validator orders the blocks, and absent under L1 sequencing, where the L1 does; the encoding tells an absent key from every key. Under validator sequencing the publisher key is the validator key too. Under L1 sequencing the identity does not name the validator, and whose root signatures a client accepts is settled by the validator key it is configured with: rotating that key is an update of every client’s trusted configuration and leaves the identity and the genesis leaf unchanged, whereas under validator sequencing a new validator key is a new network. The genesis leaf commits the identity (see [Ledger accumulator](#ledger-accumulator)), and the validator signs it with every root and every L2 block. Full nodes and light clients are configured with the same values and derive the identity themselves.

  Independent ledger deployments must differ in at least one committed parameter, which the nonce ensures. The L1 chain, DA scan origin, bridge script and [genesis deposit](#genesis-deposit) are outside the identity preimage. Deployments that differ only in those settings use distinct DA identifiers.
* **Publisher key**: The key of the deployment’s one [publisher](#publisher), fixed per deployment as a consensus parameter, and the key ledger leaves attribute sigils to. Under L1 sequencing it signs every bundle and every receipt, and consensus accepts published sigils only in bundles it signed (see [Consensus rules](#consensus-rules)). Under validator sequencing the validator is the publisher: the publisher key is the validator key, which signs each L2 block and every receipt.
* **$T_{\mathsf{L1}}$**: The L1 block time, about 600 seconds on Bitcoin. It is a property of the L1, not a protocol choice.
* **$T_{\mathsf{L2}}$**: The L2 block time. Under L1 sequencing it is not a parameter, and $T_{\mathsf{L2}}\ge T_{\mathsf{L1}}$. Under validator sequencing it is a deployment parameter that may be shorter than $T_{\mathsf{L1}}$. $A$ and $B$ are counted in L2 blocks, so their shortest duration in time is $A\cdot T_{\mathsf{L2}}$ and $B\cdot T_{\mathsf{L2}}$. Shortening $T_{\mathsf{L2}}$ shortens both windows unless $A$ and $B$ grow with it.
* $\mathsf{BRIDGE\_SCRIPT}$: The L1 output script that receives deposits (see [Deposit coin](#deposit-coin)).
* **$A\ge1$ (`MAX_ANCHOR_AGE`)**: The maximum anchor age, in Shielded CSV blocks. A sigil published in block $n$, with anchor at height $a$, is admissible only if its anchor is a ledger prefix and:
  $$
  1\le n-a\le A.
  $$
* **$B\ge1$ (`UNIQUENESS_WINDOW`)**: The nullifier uniqueness window, in Shielded CSV blocks. A nullifier accepted in block $j$ is refused in blocks $(j, j+B)$ and admissible again from block $j+B$.
* **$A\le B$**: Lifetime uniqueness does not depend on $A$, but two other properties require $A\le B$, and both hold at $A=B$:
  * Consider a sigil accepted in block $n$ with anchor height $a$ and included again in a later block $n'$, as after a DA reorganisation under L1 sequencing. It is refused as spent while $n'-n<B$ and as stale once $n'-a>A$. Since $n-a\ge1$, every $n'>n$ is covered if and only if $A\le B$.
  * Let $t$ be the height of the sigil’s signed anchor. $\mathsf{Prepare}$ requires the sigil’s anchor to be the account’s anchor, through which it has proven its key unpublished. Consensus requires $1\le n-t\le A$, and $\mathsf{verifySigil}$ requires $1\le n-t\le B$. With $A\le B$, the original preparation meets the publication-gap check through the last admissible block. If $A>B$ were permitted, a sigil landing at $B<n-t\le A$ would fail that check in both a coin’s check and $\mathsf{Ratchet}$. A later anchor requires a different signed sigil and a publication of that sigil, subject to the [replacement rules](#signing-and-retries).
* **$B'\ge B$ (retention)**: A node-local storage bound, not a consensus parameter. Keeping exactly $B$ blocks suffices to maintain and restore the live uniqueness window. Larger retention permits rebuilding older window snapshots. It changes neither sigil acceptance nor ledger roots. Historical proof availability needs each snapshot's whole $B$-block window, or snapshots stored separately, so $B'$ retained blocks do not imply $B'$ blocks of snapshot availability.

## Relations

Start with the [shared verification rules](#shared-verification-rules), which establish root authentication and state binding. The [subroutines](#subroutines) provide reusable checks for the [account transitions](#account-transitions). The final group describes [prepare proofs and coins](#prepare-proofs-and-coins), connecting ledger evidence to the coins recipients can credit.

The notation $h(\ell)$ and the consensus rules the relations rely on are those of [Consensus rules](#consensus-rules). Transition inputs implicitly include the predecessor proofs described under [Account-proof binding](#account-proof-binding).

There are two kinds of proof. Every account transition makes an **account proof**, which stays with the account’s owner. $\mathsf{Prepare}$ makes a **prepare proof** $\pi_{\mathsf{prep}}$ over an account proof; it is the one proof a sender hands over. A coin has no proof of its own: it is a prepare proof with hash paths attached.

### Shared verification rules

[Root authentication](#root-authentication) explains why a proof of history extension needs an authenticated endpoint. [Account-proof binding](#account-proof-binding) then defines what every recursive proof must certify. Both rules apply to all the relations below.

#### Root authentication

A history proof establishes extension, not consensus validity. Clients authenticate an adopted ledger root $\ell$ using the validator’s Schnorr signature over $\mathsf{H}_{\mathsf{root}}(\mathsf{net},\ell)$, a domain-separated hash of the [network identity](#parameters) and the root whose separator differs from those of a signed bundle, a signed block and a receipt. A client derives $\mathsf{net}$ from its own parameters and rejects a signature that does not verify under it, as one made for another network does not. Clients authenticate earlier roots through history proofs linking them to that adopted root.

An account’s $\mathsf{ledgerState}$ is private, bound by its commitment. Its owner must not treat the account as anchored to an authenticated ledger unless that ledger is authenticated. Proving it a prefix of an authenticated root suffices.

A coin’s check binds its time to the proven finalisation. The $\mathsf{Receive}$ relation establishes that this time lies in the receiving account’s updated ledger history.

#### Account-proof binding

Each proof exposes one public digest, and nothing else:

* an account proof, the commitment $C_\sigma=\mathsf{cm}(\sigma)$ to its complete output state;
* a prepare proof, $\mathsf{prep}=\mathsf{H}_{\mathsf{PREP}}(\xi_d\,\|\,R\,\|\,N)$ when $f=\mathsf{false}$, or a finalisation $\mathsf{fin}=\mathsf{H}_{\mathsf{FIN}}(R\,\|\,\ell_{\mathsf{pub}}\,\|\,N)$ when $f=\mathsf{true}$.

The digest’s kind word tells the three apart, so a relation that opens one refuses the others. Every other field is a private witness, the predecessor’s digest included. A proof handed over may travel with the preimage of its digest, which its holder checks against it.

Every non-genesis transition:

1. recursively verifies a predecessor proof: the account’s account proof, or for $\mathsf{Ratchet}$ the account’s own prepare proof with $f=\mathsf{false}$, which certifies the committed state $\Sigma$ through the $\mathsf{cm}$ in $\xi_d$ (see [Prepare](#1-prepare));
2. checks that its private input account state opens the commitment certified by that proof;
3. enforces the transition’s constraints; and
4. produces an account proof of the complete output state.

$\mathsf{Genesis}$ is the only account-proof base case. $\mathsf{Prepare}$ verifies an account proof and produces no account state. $\mathsf{Receive}$ additionally verifies the prepare proof of the incoming coin. The deposit account has no account proof: a deposit coin is credited by $\mathsf{ReceiveDeposit}$, which verifies only the receiver’s account proof and checks the deposit through its sigil (see [Coins](#4-coins)).

The predecessor proofs and commitment-opening witnesses are implicit in the relation inputs below.

### Subroutines

[newer](#1-newer) orders two ledgers on one chain, and [verifySigil](#2-verifysigil) checks a finalisation. These helpers are called within relations and do not produce independent proofs.

#### 1. newer

After $\mathsf{Genesis}$, $\mathsf{Exclude}$ and $\mathsf{Receive}$ change an account’s ledger state only through this subroutine, and $\mathsf{Ratchet}$ sets it to the publication ledger.

$$
\mathsf{newer}(\lambda,\ell,b,\pi_{\mathsf{hist}})
$$

**Arguments**

| Field | Meaning |
| --- | --- |
| $\lambda$ | The account’s ledger state. |
| $\ell$ | Another ledger. |
| $b$ | A witness bit: whether $\ell$ extends $\lambda$ or $\lambda$ extends $\ell$. |
| $\pi_{\mathsf{hist}}$ | One prefix proof, from the older to the newer. |

**Checks**

1. If $\ell$ extends $\lambda$, verify that $\lambda$ is a prefix of $\ell$ and return $\ell$.
2. Otherwise verify that $\ell$ is a prefix of $\lambda$ and return $\lambda$.

Prefix proofs are reflexive, so either value of $b$ holds equal ledgers.

#### 2. verifySigil

Checks that a prepared sigil was published close enough after its anchor. It is then the first publication of its key after the account’s last finalisation. $\xi_d$ and its anchor $\ell_t$ are taken from the statement of a prepare proof with $f=\mathsf{false}$ that the caller has verified. That proof ties $\xi_d$ to its committed state, whose anchor invariant shows the key unpublished from the account’s last finalisation through $t=h(\ell_t)$.

$$
\mathsf{verifySigil}
(\xi_d,\ell_t,\Pi_{\mathsf{pub}},\ell_{\mathsf{pub}},\pi_t)
$$

**Arguments**

| Field | Meaning |
| --- | --- |
| $\xi_d$, $\ell_t$ | Sigil digest and its anchor, from the verified prepare-proof statement. |
| $\Pi_{\mathsf{pub}}$, $\ell_{\mathsf{pub}}$ | Publication proof and ledger. |
| $\pi_t$ | Proof that $\ell_t$ is a prefix of the publication ledger. |

**Checks**

1. $\Pi_{\mathsf{pub}}$ opens a leaf $\mathsf{H}_{\mathsf{SIGIL}}(\xi_d\,\|\,R\,\|\,\mathsf{publisher})$ in the $\mathsf{sigilRoot}$ of a block leaf, with $R$ and $\mathsf{publisher}$ free witness. $\xi.\mathsf{sig}$ is not verified.
2. That block leaf is the newest leaf of $\ell_{\mathsf{pub}}$, at height $n=h(\ell_{\mathsf{pub}})$.
3. The history proof $\pi_t$ shows that $\ell_t$ is a prefix of $\ell_{\mathsf{pub}}$. The count $\ell_t.N$ determines the ordinal $t$ of the anchor.
4. The publication block follows the anchor by at most $B$ blocks: $1\le n-t\le B.$ The account’s anchor invariant and consensus’s uniqueness window then together cover every possible earlier publication, from the account’s last finalisation through publication.

$\mathsf{verifySigil}$ reads no account state: its inputs are a sigil digest, two ledgers and the proofs linking them. Anyone who holds $\pi_{\mathsf{prep}}$ can therefore run it once the sigil is published.

### Account transitions

[Genesis](#1-genesis) creates the initial state. An account can then [exclude its key from new blocks](#2-exclude), [send coins](#3-send-outgoing-coins), [ratchet after publication](#4-ratchet), [receive coins](#5-receive-incoming-coin), or [receive deposits](#6-receive-deposit). Each entry presents its public statement, private witness and constraints in that order.

Each account transition exposes one digest, the commitment to its complete output state. Every account field is private.

Protocol parameters, including the uniqueness window $B$, are verifier-supplied configuration. Each recursive verification of an account or prepare proof uses the same configured $B$ as its enclosing verifier. In particular, the $B$ used to check exclusion tile spacing must equal the ledger’s actual uniqueness window. Authenticated tiles establish their contents, so the verifier still needs the configured window to determine how many blocks they cover. $B$ is thus a public input to every such verification, fixed by the verifier’s configuration. The statement tables below list the digest a proof exposes and do not repeat it. Root authentication remains external to these relations (see [Root authentication](#root-authentication)).

These relations produce a new account state. Genesis is the base case; every other transition verifies a predecessor proof.

<a id="genesis"></a>

#### 1. Genesis

$\mathsf{Genesis}$ requires no on-chain publication. The account may receive coins before its first finalisation.

**Public statement**

| Field | Meaning |
| --- | --- |
| $C_\sigma=\mathsf{cm}(\sigma)$ | Commitment to the complete genesis state. |

**Private witness**

| Field | Meaning |
| --- | --- |
| $\ell$, $\mathsf{salt}$ | Genesis ledger and secret salt. |
| $\mathsf{nf}_0$, $\mathsf{nf}_1$ | First and next nullifier digests, supplied by the client. |
| $\sigma$ | Complete output state and its commitment opening. |

**Constraints**

1. Check $B\ge1$.
2. Set $\sigma.\mathsf{ledgerState}:=\ell$ and $\sigma.\mathsf{anchor}:=\ell$, and check $\ell.N\ge1$, so that $h(\ell)$ is a block.
3. Set $\sigma.\mathsf{nf}_{\mathsf{cur}}:=\mathsf{nf}_0$.
4. Check $\sigma.\mathsf{id}=\mathsf{H}_{\mathsf{ID}}(\ell.\mathsf{root}\,\|\,\sigma.\mathsf{nf}_{\mathsf{cur}}\,\|\,\mathsf{salt}\,\|\,\ell.N)$.
5. Set $\sigma.\mathsf{balance}:=0$.
6. Set $\sigma.\mathsf{nf}_{\mathsf{next}}:=\mathsf{nf}_1$.
7. Set $\mathsf{receivedCoins}$, $\mathsf{pending}$ and $\mathsf{finalisations}$ empty.

The client computes both digests from its keys outside the relation. Genesis binds the supplied $\mathsf{nf}_0$ to the ID and binds both digests through the output commitment. $\mathsf{Prepare}$ commits to the state’s current digest in $\xi_d$. To use a signed publication in $\mathsf{Ratchet}$ or to complete a prepared coin, the publication proof must open that same $\xi_d$ in the ledger. The ledger has computed its nullifier digest from the signature’s public key.

> **Soundness note.** Under collision resistance, two genesis states with the same ID bind the same first digest $\mathsf{nf}_0$ and genesis ledger $\ell$. A first finalisation must use a publication after $\ell$ with this digest. The first occurrence of the digest after $\ell$ excludes every later one by the anchor invariant and $\mathsf{verifySigil}$’s bound. That occurrence binds a single state commitment, so competing states cannot both finalise under the first digest. A publication under another ID commits to a different state and cannot be used here. Earlier occurrences at or before $\ell$ lie outside the exclusion interval. This argument assumes the account and prepare proof constraints are enforced.

<a id="exclude"></a>

#### 2. Exclude

$\mathsf{Exclude}$ moves the account anchor forward over blocks proven free of $\sigma.\mathsf{nf}_{\mathsf{cur}}$, three window tiles a step (see [Exclusion evidence](#3-exclusion-evidence)). A dormant account runs several steps. Catching up is a step to a ledger $\ell$ that extends $\sigma.\mathsf{ledgerState}$, after which $\mathsf{anchor}=\mathsf{ledgerState}=\ell$.

**Public statement**

| Field | Meaning |
| --- | --- |
| $C_{\sigma\prime}=\mathsf{cm}(\sigma\prime)$ | Commitment to the complete output state. |

**Private witness**

| Field | Meaning |
| --- | --- |
| $\sigma$ | Input state and its commitment opening. |
| Predecessor proof | Account proof certifying the input state. |
| $\ell$, $b$, $\pi_{\mathsf{hist}}$ | The ledger the anchor moves to, its order against $\sigma.\mathsf{ledgerState}$, and the prefix proof. |
| Tiles $1,2,3$ | Each a block leaf at ordinal $h_j$ with its path under $\ell$, and an absence proof in its window root. |
| $\sigma\prime$ | Complete output state and its commitment opening. |

**Constraints**

With $a=h(\sigma.\mathsf{anchor})$ and $h_0=a$:

1. Set $\lambda:=\mathsf{newer}(\sigma.\mathsf{ledgerState},\ell,b,\pi_{\mathsf{hist}})$.
2. For each tile $j$, verify that its block leaf opens at ordinal $h_j$ under $\ell$, and that $\sigma.\mathsf{nf}_{\mathsf{cur}}$ is absent from its window root.
3. Check $0\le h_j-h_{j-1}\le B$ for $j=1,2,3$, and $h_3=h(\ell)$.
4. Set $\sigma'.\mathsf{anchor}:=\ell$ and $\sigma'.\mathsf{ledgerState}:=\lambda$.
5. Preserve all other account fields.

A tile at $h$ shows the key unpublished in $(h-B,h]$, so the tiles cover every block of $(a,h(\ell)]$, and no chain of steps moves an anchor past a publication of its key. A repeated tile pads a step that needs fewer than three. A dormant span of $T$ blocks takes $\lceil T/B\rceil$ tiles in $\lceil T/(3B)\rceil$ steps.

No proof that the anchor is a prefix of $\ell$ runs. The [anchor invariant](#anchor-prefix-invariant) gives it with the one prefix proof of constraint 1: if $\ell$ extends $\mathsf{ledgerState}$, then $\mathsf{anchor}\preceq\mathsf{ledgerState}\preceq\ell$; if $\ell$ is a prefix of $\mathsf{ledgerState}$, both are prefixes of one root and constraint 3 gives $h(\mathsf{anchor})\le h(\ell)$, so $\mathsf{anchor}\preceq\ell$. The intermediate ledgers a dormant account steps through are signed by no validator. Each is a prefix of the next, and the last is the anchor of a sigil, which consensus checks to be a ledger prefix, so every one is real history by the time a sigil is admitted. An account stepped along a ledger that is not the real one can never publish.

The first tile may sit a whole window after the anchor, $h_1\le h(\mathsf{anchor})+B$: the anchor’s own block needs no cover.

> **Soundness note.** Two sigils that a given valid account’s proofs can consume never lie in the same block; a sigil carrying one of its keys but another anchor is not one of them. Three facts give this:
>
> * hash binding: a sigil carrying $\ell_t$ cannot sit in a block that $\ell_t$ commits to, so it is published at $n>t$;
> * consensus’s within-block nullifier check: one block accepts at most one sigil under a key;
> * the proof binding the sigil’s anchor to the account’s anchor: [Prepare](#1-prepare) states $\xi_d$ over the account’s own anchor, so a state’s proofs consume only sigils carrying that state’s anchor.
>
> Let $a^*$ be the anchor’s height when $\mathsf{nf}_{\mathsf{cur}}$ became the current key, at $\mathsf{Genesis}$ or $\mathsf{Ratchet}$. $\mathsf{Exclude}$ only moves the anchor forward, so every sigil a descendant state prepares under that key has $t\ge a^*$ and is published at $n>a^*$; none lies in block $a^*$. Two states that differ share an ancestor, and at the last one they share the current key and $a^*$. Each must publish that key after $a^*$, at $n_1\le n_2$. If $n_1=n_2$, the block accepts one of them. Otherwise the second state’s tiles and consensus’s window show its key absent from $(a^*,n_2)$, which holds $n_1$. So one of the two never finalises, whatever block $a^*$ holds. Steps therefore chain on tiles spaced exactly $B$, with no tile repeated at a boundary.

<a id="send-outgoing-coin"></a>

#### 3. Send outgoing coins

**Public statement**

| Field | Meaning |
| --- | --- |
| $C_{\sigma\prime}=\mathsf{cm}(\sigma\prime)$ | Commitment to the complete output state. |

**Private witness**

| Field | Meaning |
| --- | --- |
| $\sigma$ | Input state and its commitment opening. |
| Predecessor proof | Account proof certifying the input state. |
| $c_1,\dots,c_{16}$ | Sixteen outgoing coins: each a seed, a recipient and a value. |
| $\sigma\prime$ | Complete output state and its commitment opening. |

**Constraints**

1. Check that $\sigma.N$ is a multiple of 16.
2. For each slot $k=1,\dots,16$ in order, constrain $0\le c_k.\mathsf{value}\le\mathsf{MAX\_MONEY}$, check $\mathsf{balance}\ge c_k.\mathsf{value}$, and set $\mathsf{balance}:=\mathsf{balance}-c_k.\mathsf{value}$.
3. Append the outgoing leaves $\mathsf{H}_{\mathsf{OUT\_COIN}}(c_k.\mathsf{seed}\,\|\,c_k.\mathsf{recipient}\,\|\,c_k.\mathsf{value})$ at indices $N$ through $N+15$ of the pending tree, through its frontier, preserving every existing leaf. Set $\sigma'.N:=N+16$, which must stay below $4^{D_P}$.
4. Preserve all other account fields.

An unused slot holds a filler (see [Coin](#coin)). $\mathsf{Send}$ does not check the seeds, which are the sender’s to choose. The outgoing leaf has no anchor, so $\mathsf{Send}$ constrains none. A coin’s time is established when it is [checked](#4-coins).

<a id="ratchet"></a>

#### 4. Ratchet

$\mathsf{Ratchet}$ applies a successful publication. Its predecessor proof is the account’s own prepare proof with $f=\mathsf{false}$, not an account proof. The input state $\Sigma$ must open the commitment and match the nullifier digest that proof’s $\xi_d$ names.

**Public statement**

| Field | Meaning |
| --- | --- |
| $C_{\sigma\prime}=\mathsf{cm}(\sigma\prime)$ | Commitment to the complete output state. |

**Private witness**

| Field | Meaning |
| --- | --- |
| $\Sigma$ | Committed input state and its commitment opening. |
| $\pi_{\mathsf{prep}}$ | Prepare proof with $f=\mathsf{false}$, stating $\xi_d=\mathsf{H}_{\mathsf{XI}}(\mathsf{nf}\,\|\,\mathsf{cm}\,\|\,\ell_t)$, $R$ and $N$. |
| $\Pi_{\mathsf{pub}}$, $\ell_{\mathsf{pub}}$ | Publication proof and ledger. |
| $\pi_t$ | History proof from $\ell_t$ to the publication ledger. |
| Next nullifier digest | Digest supplied by the client under the same rules as Genesis. |
| $\sigma\prime$ | Complete output state and its commitment opening. |

**Constraints**

1. Execute $\mathsf{verifySigil}(\xi_d,\ell_t,\Pi_{\mathsf{pub}},\ell_{\mathsf{pub}},\pi_t)$.
2. Check $\mathsf{cm}=\mathsf{cm}(\Sigma)$, using the private opening, and $\mathsf{nf}=\Sigma.\mathsf{nf}_{\mathsf{cur}}$.
3. Append the finalisation $\mathsf{H}_{\mathsf{FIN}}(\Sigma.R\,\|\,\ell_{\mathsf{pub}}\,\|\,\Sigma.N)$ to $\mathsf{finalisations}$, which must stay below $4^{D_H}$ leaves, and set the pending tree empty.
4. Set $\sigma'.\mathsf{nf}_{\mathsf{cur}}:=\Sigma.\mathsf{nf}_{\mathsf{next}}$, and $\sigma'.\mathsf{nf}_{\mathsf{next}}$ to the supplied next key’s digest.
5. Set $\sigma'.\mathsf{anchor}:=\sigma'.\mathsf{ledgerState}:=\ell_{\mathsf{pub}}$.
6. Preserve $\mathsf{id}$, $\mathsf{balance}$ and $\mathsf{receivedCoins}$.

$\Sigma.\mathsf{ledgerState}$ is $\ell_t$, since $\mathsf{Prepare}$ required the account caught up, so $\pi_t$ also shows $\Sigma.\mathsf{ledgerState}$ a prefix of $\ell_{\mathsf{pub}}$. $\ell_{\mathsf{pub}}$ is determined: the sigil’s block is its newest.

The input must be the exact state committed by the published sigil. Changes to a candidate state require a different commitment; they cannot be applied under an existing signature.

<a id="receive-incoming-coin"></a>

#### 5. Receive incoming coin

**Public statement**

| Field | Meaning |
| --- | --- |
| $C_{\sigma\prime}=\mathsf{cm}(\sigma\prime)$ | Commitment to the complete output state. |

**Private witness**

| Field | Meaning |
| --- | --- |
| $\sigma$ | Input state and its commitment opening. |
| Predecessor proof | Account proof certifying the input state. |
| Coin | Its prepare proof, outgoing leaf, path and index, and, when $f=\mathsf{false}$, the publication witness $\Pi_{\mathsf{pub}}$, $\ell_{\mathsf{pub}}$, $\pi_t$ (see [Coins](#4-coins)). |
| Address opening | Blinding randomness $r$ of the recipient address. |
| $b$, $\pi_{\mathsf{hist}}$ | The order of the coin’s time against $\sigma.\mathsf{ledgerState}$, and the prefix proof. |
| $\pi_{\mathsf{ins}}$ | Insertion proof for $\mathsf{coinID}$ into $\sigma.\mathsf{receivedCoins}$. |
| $\sigma\prime$ | Complete output state and its commitment opening. |

**Constraints**

1. Check the coin (see [Coins](#4-coins)), recursively verifying its prepare proof. Its time is $\ell_c$.
2. Verify that $\mathsf{c.recipient}=\mathsf{H}_{\mathsf{ADDRESS}}(\sigma.\mathsf{id}\,\|\,r)$.
3. Verify that $\mathsf{coinID}=\mathsf{H}_{\mathsf{SEND}}(c.\mathsf{seed})$ is absent from $\sigma.\mathsf{receivedCoins}$, and insert it at the set’s next index $n$ by the same gap leaf; set $\sigma'.n:=n+1$, refusing a full set. A later delivery of the same coin, under either kind of prepare proof, has the same ID.
4. Set $\sigma'.\mathsf{ledgerState}:=\mathsf{newer}(\sigma.\mathsf{ledgerState},\ell_c,b,\pi_{\mathsf{hist}})$.
5. Constrain $0\le c.\mathsf{value}\le\mathsf{MAX\_MONEY}$.
6. Set:
   $$
   \sigma'.\mathsf{balance}
   =\sigma.\mathsf{balance}+c.\mathsf{value},
   $$
   without wraparound and with the result at most $\mathsf{MAX\_MONEY}$.
7. Preserve all other account fields.

The history check always places the coin’s time in the history of the output account’s ledger state; only when $\ell_c$ extends it does the ledger state change. $\mathsf{anchor}$ carries over: a receive that moves the ledger state past it means the next $\mathsf{Exclude}$ reaches the new ledger state. A withdrawal commitment has no opening as an address, so the opening constraint rejects a withdrawal coin for every account.

There is no standalone ledger update: an account moves its ledger state forward by $\mathsf{Exclude}$, which moves its anchor with it.

#### 6. Receive deposit

$\mathsf{ReceiveDeposit}$ credits a [deposit coin](#deposit-coin). It is $\mathsf{Receive}$ with the coin checked from public data instead of a prepare proof: the deposit account has no proof, so this transition verifies one predecessor proof, the receiving account’s.

**Public statement**

| Field | Meaning |
| --- | --- |
| $C_{\sigma\prime}=\mathsf{cm}(\sigma\prime)$ | Commitment to the complete output state. |

**Private witness**

| Field | Meaning |
| --- | --- |
| $\sigma$ | Input state and its commitment opening. |
| Predecessor proof | Account proof certifying the input state. |
| Deposit coin | $\ell$, the deposit tree $(R,N)$, the coin’s outgoing leaf, path and index, and the deposit sigil’s publication witness $\Pi_{\mathsf{pub}}$, $\ell_{\mathsf{pub}}$ (see [Coins](#deposit-coin-proof)). |
| Address opening | Blinding randomness $r$ of the recipient address. |
| $b$, $\pi_{\mathsf{hist}}$ | The order of $\ell_{\mathsf{pub}}$ against $\sigma.\mathsf{ledgerState}$, and the prefix proof. |
| $\pi_{\mathsf{ins}}$ | Insertion proof for $\mathsf{coinID}$ into $\sigma.\mathsf{receivedCoins}$. |
| $\sigma\prime$ | Complete output state and its commitment opening. |

**Constraints**

1. Check the deposit coin (see [Coins](#deposit-coin-proof)). Its time is $\ell_c:=\ell_{\mathsf{pub}}$.
2. Apply the constraints in steps 2–7 of [Receive](#5-receive-incoming-coin), using $\mathsf{coinID}=\mathsf{H}_{\mathsf{DEP}}(c.\mathsf{seed})$ in step 3.

### Prepare proofs and coins

[Prepare](#1-prepare) certifies a state for others to read. [Publication proofs](#2-publication-proofs) and [exclusion evidence](#3-exclusion-evidence) are the ledger evidence the relations open, and [coins](#4-coins) let recipients credit the finalised coins.

<a id="prepare-sigil"></a>

#### 1. Prepare

$\mathsf{Prepare}$ is not an account transition and produces no account state. It verifies an account proof and states one digest about that state, chosen by its bit $f$: before publication, the sigil the state is finalised by ($f=\mathsf{false}$); after the account has ratcheted, one of its finalisations ($f=\mathsf{true}$). Its proof $\pi_{\mathsf{prep}}$ with $f=\mathsf{false}$ is the predecessor of the $\mathsf{Ratchet}$ that applies the sigil, and every coin is checked against a $\pi_{\mathsf{prep}}$.

**Public statement**

| Field | Meaning |
| --- | --- |
| $\mathsf{prep}$ or $\mathsf{fin}$ | $\mathsf{H}_{\mathsf{PREP}}(\xi_d\,\|\,R\,\|\,N)$ when $f=\mathsf{false}$; $\mathsf{H}_{\mathsf{FIN}}(R\,\|\,\ell_{\mathsf{pub}}\,\|\,N)$ when $f=\mathsf{true}$. |

**Private witness**

| Field | Meaning |
| --- | --- |
| $\sigma$ | Complete state and its commitment opening. |
| Account proof | Proof certifying $\sigma$. |
| $f$ | The bit. |
| $\phi$, its path | When $f=\mathsf{true}$: a finalisation $(R,\ell_{\mathsf{pub}},N)$ and its path in $\sigma.\mathsf{finalisations}$. |

**Constraints**

1. Verify the account proof of $\sigma$, bound to its complete state commitment.
2. If $f=\mathsf{false}$:
   1. Check $\sigma.\mathsf{anchor}=\sigma.\mathsf{ledgerState}$, and call it $\ell_t$.
   2. Set $\xi_d:=\mathsf{H}_{\mathsf{XI}}(\sigma.\mathsf{nf}_{\mathsf{cur}}\,\|\,\mathsf{cm}(\sigma)\,\|\,\ell_t)$.
   3. Expose $\mathsf{prep}=\mathsf{H}_{\mathsf{PREP}}(\xi_d\,\|\,\sigma.R\,\|\,\sigma.N)$.
3. If $f=\mathsf{true}$:
   1. Verify that $\mathsf{H}_{\mathsf{FIN}}(\phi)$ opens in $\sigma.\mathsf{finalisations}$ at an index below $F$.
   2. Expose $\mathsf{fin}=\mathsf{H}_{\mathsf{FIN}}(\phi)$.

With $f=\mathsf{false}$ the sigil’s anchor is the account’s anchor, so the account’s $\mathsf{Exclude}$ steps are the sigil’s exclusion proof, and consensus anchor freshness and exclusion freshness refer to the same ledger. The client signs $\xi$ at the signed root of $\ell_t$. $\mathsf{Prepare}$ reads no signature, so the client may sign before or after it proves. A receipt alone does not establish the anchor’s equality; the proof does.

With $f=\mathsf{true}$ the finalisation records a publication the account’s $\mathsf{Ratchet}$ already checked, so no sigil or publication proof is read. Any past finalisation qualifies, not only the latest. A sender therefore delivers again, from its current state, any coin it ever finalised, and keeps no proof of an earlier state to do so.

$R$ and $N$ are public to whoever holds $\pi_{\mathsf{prep}}$ so that the sender proves its state once per sigil, however many coins the sigil finalises. Each coin is then opened under $R$ at an index below $N$, which any holder of the handoff checks without the sender (see [Coins](#4-coins)). A payment to many recipients costs one $\pi_{\mathsf{prep}}$, not one proof over the sender’s state per coin.

Everything else about $\sigma$ stays private, including its anchor before it caught up, its ledger state, its received set, its finalisations and its balance. A recipient holding $\pi_{\mathsf{prep}}$ with $f=\mathsf{false}$ learns $\xi_d$, which names one publication, and its anchor $\ell_t$; with $f=\mathsf{true}$, the finalisation’s publication ledger, which is the coin’s time.

The pending tree holds only the coins sent since the last finalisation, and $\mathsf{Ratchet}$ empties it. So $R$ is fresh at every finalisation, and $N$ is the size of that batch, a multiple of 16, not a lifetime count. Two finalisations of one account share no leaf, so neither their roots nor their paths link them. An empty batch, $(Z_{D_P},0)$, is the same for every account and carries no coin. Within one batch, every recipient sees the same $R$ and $N$ and its own coin’s index, so recipients who compare can tell that they were paid together, in one finalisation, and each learns the batch’s size. A path shows other leaves only as hashes, so it reveals no other coin’s seed, recipient or value. A filler’s seed is chosen like a payment’s, so a path does not show which sibling slots hold fillers. A delivery with $f=\mathsf{true}$ names the same finalisation, so it links to its batch in the same way. A sender that wants groups of recipients unlinked gives each group its own finalisation.

<a id="publication-proofs"></a>

#### 2. Publication proofs

**Public statement**

| Field | Meaning |
| --- | --- |
| $\xi_d$ | Published sigil, by its digest. |
| $\ell_{\mathsf{pub}}$ | Ledger whose newest block contains the sigil. |

**Proof data**

| Field | Meaning |
| --- | --- |
| Sigil leaf and path | The leaf’s nonce and publisher, and its path under the block’s $\mathsf{sigilRoot}$. |
| Block leaf and history path | Open the newest block under $\ell_{\mathsf{pub}}$. |

**Checks**

A publication proof authenticates:

1. the sigil’s leaf-bound fields as a leaf of a block’s $\mathsf{sigilRoot}$; and
2. that block’s leaf as the newest leaf of $\ell_{\mathsf{pub}}$.

The check is hash-only. It does not verify $\xi.\mathsf{sig}$, and the response $s$ is no part of the leaf. $\mathsf{verifySigil}$ adds the prefix proof from the sigil’s anchor.

A sigil has one as soon as it is L2-confirmed (see [Confirmations](#confirmations)). Under L1 sequencing that is once the DA block carrying it exists. Under validator sequencing it is as soon as the validator signs the block’s root, before it posts the block.

A lookup for a prepared sigil specifies its publication key $\xi.\mathsf{nullifier}$ and its anchor $\ell_t$, both of which a recipient holds from the handoff. The service returns the first publication after $\ell_t$. Service behaviour is not trusted. The client verifies the publication, and a publication other than the prepared sigil itself fails $\mathsf{verifySigil}$.

<a id="exclusion-proofs"></a>

#### 3. Exclusion evidence

**Public statement**

| Field | Meaning |
| --- | --- |
| Publication key | Key whose absence is claimed, by its digest $\mathsf{nf}$. |
| Requested interval | The blocks after the account anchor through an endpoint. |
| $\ell$ | Ledger the tiles open under. |

**Proof data**

| Field | Meaning |
| --- | --- |
| Tiles | Block leaves at heights $h_j$, each with its history path under $\ell$. |
| Gap leaves and paths | Prove $\mathsf{nf}$ absent from each tile’s window root. |

A **tile** is one block’s window, authenticated by its block leaf. A tile at height $h$ shows the key unpublished in blocks $(h-B,h]$. For a key and an interval, a vRPC selects tiles whose windows cover it and proves absence in each; the client checks heights, coverage and authentication as $\mathsf{Exclude}$ does, three tiles a step.

<a id="coin-proofs"></a>

#### 4. Coins

A **coin** is a prepare proof $\pi_{\mathsf{prep}}$, the coin’s outgoing leaf, its path and index $i$ in the pending tree $\pi_{\mathsf{prep}}$ names, and, when $f=\mathsf{false}$, the sigil’s publication witness: the sigil leaf and its path, the block leaf and its history path, and the prefix proof from $\ell_t$. No prover runs to make one. Its check is hash-only beside the verification of $\pi_{\mathsf{prep}}$: a recipient runs it before proving $\mathsf{Receive}$, $\mathsf{Receive}$ runs it inside its proof, and the [bridge](#bridge) runs it in place of proving anything.

<a id="finalised-account-coin-proof"></a>

**Account coin.** Checking the coin $(\mathsf{seed},\mathsf{recipient},\mathsf{value})$:

1. Verify $\pi_{\mathsf{prep}}$, whose statement gives $R$ and $N$ and either $\xi_d$ with its anchor $\ell_t$ or a finalisation.
2. Verify that the outgoing leaf $\mathsf{H}_{\mathsf{OUT\_COIN}}(\mathsf{seed}\,\|\,\mathsf{recipient}\,\|\,\mathsf{value})$ opens at index $i<N$ under $R$.
3. If $f=\mathsf{false}$, execute $\mathsf{verifySigil}(\xi_d,\ell_t,\Pi_{\mathsf{pub}},\ell_{\mathsf{pub}},\pi_t)$; the coin’s time is $\ell_{\mathsf{pub}}$.
4. If $f=\mathsf{true}$, the coin’s time is the finalisation’s $\ell_{\mathsf{pub}}$.

Every coin accepted lies in the state committed by a sigil that is the first publication of its key after the account’s last finalisation: for $f=\mathsf{false}$ by $\mathsf{verifySigil}$, and for $f=\mathsf{true}$ by the sender’s $\mathsf{Ratchet}$ that recorded the finalisation. These are exactly the coins that publication finalises: every leaf of the committed pending tree, at indices below $N$.

$R$, $N$ and the time are the same for every coin one sigil finalises. One $\pi_{\mathsf{prep}}$ and one publication proof therefore serve all of them, and recipients can recognise coins paid in the same finalisation (see [Prepare](#1-prepare)).

<a id="deposit-coin-proof"></a>

**Deposit coin.** The deposit account has no account proof and so no prepare proof. $\mathsf{ReceiveDeposit}$ checks a deposit coin from public data instead, with the deposit sigil’s publication:

| Field | Meaning |
| --- | --- |
| $\ell$ | Ledger preceding the deposit block. |
| $(R,N)$ | The deposit tree: the block’s deposit coins in consensus order. |
| $i$ | Zero-based index of the deposit coin. |
| $\ell_{\mathsf{pub}}$, $\Pi_{\mathsf{pub}}$ | Publication ledger and the deposit sigil’s publication proof. |

1. Compute $\mathsf{nf}_{\mathsf{dep}}(\ell)$, $\Sigma_{\mathsf{dep}}$ and $\xi_{\mathsf{dep}}$ from $\ell$ and $(R,N)$, as given under the [deposit account](#deposit-account) and [deposit sigil](#deposit-sigil).
2. Verify that $\Pi_{\mathsf{pub}}$ places the leaf $\mathsf{H}_{\mathsf{SIGIL}}(\xi_{\mathsf{dep}}\,\|\,0^{32}\,\|\,0^{32})$ in the $\mathsf{sigilRoot}$ at height $h(\ell_{\mathsf{pub}})$, the newest block of $\ell_{\mathsf{pub}}$.
3. Verify that the coin’s outgoing leaf opens at index $i<N$ under $R$.
4. Constrain $0\le\mathsf{value}\le\mathsf{MAX\_MONEY}$. A Bitcoin output cannot exceed $\mathsf{MAX\_MONEY}$, which is no lower than Bitcoin’s own limit on an output’s value, so this always holds for a real deposit and no deposit is made unreceivable by it.
5. The coin’s time is $\ell_{\mathsf{pub}}$.

No prepare proof and no exclusion evidence are involved. Under collision resistance, the deposit leaf enters a $\mathsf{sigilRoot}$ only by consensus inserting it from the L1 block or, for the genesis deposit, from its configuration. Consensus inserts one per deposit block, under a nullifier specific to that block’s $\ell$. The relation relies on the committed deposit leaf to bind $\ell$ and the coins’ order. A wrong $\ell$ or $(R,N)$ yields a different $\xi_{\mathsf{dep}}$.

> **Soundness note.** The commitment is binding and the blinding is fixed. A deposit tree other than the one consensus extracted from L1 therefore yields a different $\mathsf{cm}(\Sigma_{\mathsf{dep}})$, hence a sigil in no $\mathsf{sigilRoot}$. The check shows that the coin is one of the deposits consensus recorded for that block, and nothing more. Whether consensus extracted L1 faithfully is the audit described under the [deposit flow](#deposit-flow).

## Operation

[Architecture](#architecture) assigns the protocol’s responsibilities to nodes and trusted parties. The [wallet rules](#wallet) describe client behaviour outside the circuits, and [security considerations](#security-considerations) collect the resulting trust and privacy assumptions.

### Architecture

The [consensus layers](#consensus-layers) divide responsibility between Shielded CSV, Bitcoin, the bridge and the DA layer. The following sections distinguish [nodes](#nodes), whose responses clients verify, from [trusted parties](#trusted-parties), whose keys and behaviour the protocol relies on.

#### Consensus layers

| Component             | Responsibility                                                                             |
| --------------------- | ------------------------------------------------------------------------------------------ |
| Shielded CSV consensus | Validate sigils, enforce the recent uniqueness window, insert deposit sigils, and maintain the ledger accumulator |
| Multisig bridge       | Hold BTC deposited to $\mathsf{BRIDGE\_SCRIPT}$ and pay withdrawals (see [Bridge](#bridge))              |
| L1 Bitcoin            | Hold the native BTC backing asset and carry deposit transactions                           |
| DA layer              | Carry published sigil bundles, or under validator sequencing the validator’s L2 blocks; L1 Bitcoin is also the DA layer, and the initial demo uses Mutinynet |

#### Nodes

A [light client](#light-client) keeps private wallet state and verifies proofs, while a [full node](#full-node) derives the ledger from the DA layer. A [vRPC](#verifiable-rpc-vrpc) serves historical proofs, and an [archival node](#archival-node) retains the data needed for older ones. These roles differ in how much history they store and verify.

Anyone may run the following nodes; none of them is trusted.

<a id="light-client"></a>

**Light client**

The light client maintains the user’s plaintext account state, proofs, and local accumulator data.

It obtains publication and exclusion proofs from vRPC or archival services, verifies them, and authenticates the ledger roots it receives.

<a id="full-node"></a>

**Full node**

A full node reads the DA layer and independently enforces the Shielded CSV consensus rules, including:

* signature verification;
* sigil anchor admissibility;
* processing of candidate sigils in the order consensus fixes for the sequencing mode;
* nullifier uniqueness within the $B$-block window; and
* deposit extraction, recomputing each block’s deposit sigil directly from the L1 block.

Under validator sequencing, it applies the L2 blocks the DA layer carries in batches, in height order. It verifies the validator’s signature over each block before using it, rejects a block whose sigils do not produce the root it carries, and ignores bundles posted outside batches. It cannot check an L2 block that L1 does not yet carry.

It maintains the ledger accumulator and recent validation state. Historical proof-serving data may be pruned.

<a id="verifiable-rpc-vrpc"></a>

**Verifiable RPC (vRPC)**

A vRPC retains a range of historical sigils and corresponding accumulator data, and serves publication and exclusion proofs.

Its responses are verified by clients. No correctness assumption is placed on the service.

<a id="archival-node"></a>

**Archival node**

An archival node retains historical sigils and the data required to serve older publication and exclusion proofs.

<a id="courier"></a>

**Courier**

A courier holds [courier messages](#courier-messages) in mailboxes until their key holders collect them. A mailbox is named by a mailbox opening $(Q,b)$, as $\mathsf{H}_{\mathsf{addr}}(Q,b)$, so one address $b$ can have many mailboxes, one per key $Q$ paired with it, and a wallet collects only the ones it issued. Anyone holding a mailbox opening may post to its mailbox; only the holder of its mailbox key $Q$ may list, read or delete its contents. That is not necessarily the owner of $b$: anyone can open a mailbox for $b$ under a key of their own (see [Mailbox keys](#mailbox-keys)). Every message is encrypted, so the courier cannot read it. It does see each mailbox’s address and opening, the size and time of every post, read and delete, and every client’s network origin, from which it can link the addresses one wallet collects and the wallets that post to them (see [Security considerations](#security-considerations)). It is trusted only to deliver what it holds. It can also withhold a wallet’s backup or serve an older one it held; a wallet restored from that is as if restored from an older backup.

<a id="parties"></a>

#### Trusted parties

The [validator](#validator) enforces consensus and signs ledger roots that light clients trust. The [publisher](#publisher) collects sigils and posts signed bundles. The [bridge](#bridge) holds deposited BTC and settles withdrawal claims. Read their responsibilities alongside the [security considerations](#security-considerations) to distinguish trust in ledger validity from reliance on publication.

The following parties hold keys the protocol depends on (see [Security considerations](#security-considerations)).

<a id="validator"></a>

**Validator**

The validator enforces the consensus rules and signs ledger roots. Each signature covers the network identity with the root and verifies only under that identity. Light clients relying on these signatures trust it to enforce the rules, construct the accumulator correctly, and not equivocate. Under validator sequencing they also trust it to post every block it signs to the DA layer. These are safety assumptions in addition to the liveness assumption of non-censorship.

Under validator sequencing it is also the admitting party (see [Preconfirmations](#preconfirmations)) and the sequencer. It orders admitted sigils into at most one block per $T_{\mathsf{L2}}$ and signs each block, its root and the network identity included. It posts the blocks to the DA layer in batches, in height order, and posts again a batch the DA layer loses. It is also the publisher, so ledger leaves attribute each sigil to the validator key.

<a id="publisher"></a>

**Publisher**

Since consensus version 16, publishers aggregate independently submitted
account signatures using BIP 458. Under L1 sequencing the publisher aggregates each
bundle: the DA bundle carries each public nonce and one response scalar over
its complete ordered list, and consensus rejects the whole bundle if the
aggregate fails. Under validator sequencing each block carries its sigils'
public nonces with no response and no signature but the validator's own over
the block, and the validator aggregates per batch: one response scalar over every sigil of every
block in the batch, in order. Consensus rejects the whole batch if that
aggregate fails, so a block's account signatures can be checked only with its
whole batch. Blocks can be regrouped into other batches by anyone who has their full signatures, which the validator's node serves and a one-sigil batch shows by itself; each block's validator signature binds its contents and ordinal whichever batch carries it. Each inclusion leaf
binds the key’s digest, state commitment and anchor through the sigil digest, and the public nonce and publisher. A wallet
checks those fields and its original BIP340 signature when matching its sigil
to a publication. The [bundle format](protocol.md#what-a-client-posts) and
[batch format](protocol.md#batches) specify the signing transcripts and
canonical encodings.

The publisher receives sigils from senders and returns their receipts. Under L1 sequencing it is the admitting party (see [Preconfirmations](#preconfirmations)). It collects admitted sigils into bundles, signs them and submits them to the DA layer. It retains the sigils and bundles durably and resubmits a bundle the DA layer loses. It may be a separate party from the validator. Under validator sequencing the validator is the publisher: the publisher service posts nothing, runs with the validator, submits each sigil to it and returns the validator’s receipt. There is no separate publisher key; ledger leaves attribute sigils to the validator key, which signs ledger roots, L2 blocks and receipts.

Under L1 sequencing, the publisher counts every outstanding bundle that can still add an L2 block when admitting a sigil: a bundle whose sigils’ anchors are all inadmissible for the next block adds none. It may send several bundles in one flush provided the anchor of every outstanding receipt that is still live stays admissible in any landing order. A sigil whose anchor is already inadmissible has no live receipt (see [Preconfirmations](#preconfirmations)) and constrains neither. The publisher still resubmits the bundle that carries it, unchanged, and does not sign such a sigil into a new bundle.

In the initial iteration, the publisher and validator are the same party.

<a id="bridge"></a>

**Bridge**

The bridge is a multisig of several signers holding the BTC paid to $\mathsf{BRIDGE\_SCRIPT}$. Like the deposit account, it is a public counterparty with no Shielded CSV account. It never executes $\mathsf{Receive}$ and publishes no sigil. It runs a full node and pays a withdrawal (see [Withdrawal flow](#withdrawal-flow)) only if:

* $s$ is of a type in $\mathsf{WITHDRAWAL\_SCRIPTS}$ and $v\ge\mathsf{MIN\_WITHDRAWAL}$;
* the coin checks, with its prepare proof verified and its publication proof taken from a ledger root its own node computed. Under a validator-signed root alone, a validator that signed a root containing an invalid sigil could have coins under it paid out in BTC; and
* the L1 block carrying the sigil, or under validator sequencing the batch containing its block, has $D$ confirmations, $D$ being the bridge’s choice. A preconfirmation or L2 confirmation does not suffice. A reorganised carrying block would let the sender publish a state without the coin and keep both the BTC and its balance.

It records a withdrawal key durably before any signer signs the payout, and every signer checks the paid set independently. A payout the L1 loses is broadcast again unchanged, never rebuilt.

Once checked, the coin shows that $v$ was debited in a published valid transition the sender cannot replace. The opening shows that the leaf commits to $s$.

The payout’s withdrawal key does not link to the ledger. Anyone can check from L1 alone that no key is paid twice and that bridge outflow never exceeds inflow.

Withdrawals cannot be refunded, so users trust the bridge both to hold deposits and to pay withdrawals. The acknowledgement and the coin attribute a failure to pay, but this version defines no penalty. A BitVM bridge would verify the same claim (see [Future work](#future-work)).

The bridge has two deployment parameters:

* $\mathsf{WITHDRAWAL\_SCRIPTS}$: The L1 output script types the bridge pays withdrawals to, fixed per deployment: standard types the L1 relays.
* $\mathsf{MIN\_WITHDRAWAL}$: The minimum value of a withdrawal coin, fixed per deployment, above the dust limit of every type in $\mathsf{WITHDRAWAL\_SCRIPTS}$ plus the bridge’s fee.

### Wallet

[Genesis key generation](#genesis-key-generation) covers the account’s initial key and salt. [Mailbox keys](#mailbox-keys) covers how addresses and their keys are derived and used, and [Courier messages](#courier-messages) how wallets exchange encrypted messages through couriers. [Deposits](#deposits) covers address privacy, discovery and recovery. [Withdrawals](#withdrawals) covers payout scripts, claim openings and bridge acknowledgements. [Signing and retries](#signing-and-retries) explains when the wallet may retransmit or replace a candidate sigil. These are client responsibilities in addition to the proof constraints.

The wallet is the client-side implementation of the account relations. It holds the plaintext account state and keys, and follows these rules, which are not enforced by any circuit.

#### Genesis key generation

The client generates $P$, $\mathsf{salt}$ and every later nullifier key outside the circuit. It should derive them from its seed, so that a restored wallet can regenerate its keys given the original ledger root and rotation index from its backup: the keys as the children, by rotation index, of a master key derived from the seed and $\ell$ under its own hash domain, with $P$ at index 0, and the salt from the seed under another domain. Binding $\ell$ gives each of the client’s accounts a disjoint key schedule, so no two share a genesis key and no published key becomes another account’s genesis key.

The requirement on these keys is the one stated under [Account](#account): unpredictable to others, and never reused. A key derived by a one-way function of a secret seed and a counter that only increases meets it as a sampled key does. Deriving them also lets a wallet restored from its seed find its current key by rotation index. Freshly sampled keys would have to be backed up after every finalisation.

#### Mailbox keys

The wallet derives the secret mailbox key $q$ and blinding randomness $r$ from its seed and address index under separate hash domains. $Q$ is the BIP340 x-only public key of $q$. Seed recovery for the same account restores both derivations. Distinct accounts using the same seed and index repeat $Q$ and $r$, even across deployments. Their different account IDs produce different blinded IDs and mailboxes. Anyone comparing their mailbox openings can link them by the repeated $Q$. The wallet never uses a mailbox key as a publication key.

One key serves two purposes, under distinct domain separation: BIP340 signatures, and elliptic-curve Diffie–Hellman (ECDH) whose output is the $x$-coordinate of the shared point, the same for either point with that $x$-coordinate. No circuit enforces either use; both are wallet and service rules.

The wallet also derives an ML-KEM-768 key pair ([FIPS 203](https://csrc.nist.gov/pubs/fips/203/final)) for each address, from its seed and the address index under a further hash domain: the 64-byte seed $d\,\|\,z$ of FIPS 203 key generation is two hashes of the seed, the index and the bytes `0` and `1`. Seed recovery restores it. Every [contact card](#courier-messages) carries the 1184-byte encapsulation key $\mathsf{ek}$ of its address. An introducer and the contact it introduces itself to agree a key under these keys, so that a party that breaks the secp256k1 mailbox keys still neither reads the introduction nor reads or forges what the two then send each other (see [Courier messages](#courier-messages)).

A party verifying a signature or encrypting to an address learns its mailbox opening $(Q,b)$. The blinded ID $b$ hides the account ID, and $Q$ is visible for comparison with other openings. A signature under $Q$ is transferable evidence that the holder of the mailbox key signed. $b$ is not secret: anyone can form the mailbox $\mathsf{H}_{\mathsf{addr}}(Q',b)$ for a key $Q'$ of their own. A coin paid through such an opening still pays $b$, which only its owner can receive, but its handoff goes to the holder of $Q'$. A wallet therefore collects only from the mailboxes it issued, and credits a coin only to an address $b$ it issued.

**Mailbox access.** A wallet lists, reads or deletes the contents of its address’s mailbox at a [courier](#courier) with a request carrying the address’s mailbox opening $(Q,b)$, a time $t$ in seconds, and a BIP340 signature by $Q$ over

$$
\mathsf{H}_{\mathsf{mbox}}(\mathsf{origin}\,\|\,\mathsf{method}\,\|\,\mathsf{target}\,\|\,t),
$$

where $\mathsf{origin}$ is the courier’s origin as ASCII ([RFC 6454](https://www.rfc-editor.org/rfc/rfc6454): lowercase scheme and host, the port only if not the scheme’s default), $\mathsf{method}$ the request’s HTTP method in uppercase, $\mathsf{target}$ its path and any `?query` exactly as sent, and $t$ a `u64` big-endian; the first three are length-prefixed. The opening, $t$ and signature travel in the request’s `Authorization` header as `Mailbox` followed by a space and the lowercase hex of $Q\,\|\,b\,\|\,t\,\|\,\sigma$. The courier serves the request only if $\mathsf{H}_{\mathsf{addr}}(Q,b)$ is the mailbox the request names, the signature verifies, and $t$ is within five minutes of its own clock. It keeps no state for this: a copy replayed within the window repeats the same read, or the same deletion of the same entry, since an entry’s ID names its contents and is never reused for others, while a replayed list shows the mailbox as it then stands, so the courier encrypts every list response to $Q$ in [anonymous mode](#courier-messages). A wallet whose clock disagrees with the courier’s takes the courier’s time from the `Date` header of its responses.

$\mathsf{H}_{\mathsf{mbox}}$, $\mathsf{H}_{\mathsf{bak}}$, $\mathsf{H}_{\mathsf{req}}$, $\mathsf{H}_{\mathsf{env}}$, $\mathsf{H}_{\mathsf{intro}}$ and $\mathsf{H}_{\mathsf{contact}}$ are computed by wallets and couriers only, never in a circuit: each is a BIP340 tagged hash (SHA-256) under the tag `scsv/mbox`, `scsv/backup`, `scsv/request`, `scsv/envelope`, `scsv/introduction-key` or `scsv/contact-key`. A length-prefixed field is its length in BigSize followed by its bytes.

A wallet may list many of its mailboxes in one request. Its body is $t$ followed by $Q\,\|\,b\,\|\,\sigma$ for each mailbox, where $\sigma$ is a signature by that address’s mailbox key over the same hash, formed with the request’s own method and target. The courier checks each entry as above and returns each mailbox’s listing encrypted to that address’s mailbox key; it may bound the number of mailboxes per request. Such a request shows the courier no more than separate requests from one client would, which it can already link (see [Security considerations](#security-considerations)).

A courier also holds each wallet’s encrypted backup, under a backup key derived from the wallet’s seed alone so that the mnemonic suffices to find it. Reading the backup takes the same signature, by the backup key, as reading a mailbox, the 32-byte backup key standing in the header for the opening, so only the wallet’s owner can download even its ciphertext; replacing it takes a signature by the backup key over

$$
\mathsf{H}_{\mathsf{bak}}(\mathsf{origin}\,\|\,d_{\mathsf{old}}\,\|\,d_{\mathsf{new}}),
$$

where $d_{\mathsf{new}}$ is the SHA-256 of the new backup and $d_{\mathsf{old}}$ that of the backup it replaces, or 32 zero bytes for the first upload. The courier stores the new backup only if the signature verifies and $d_{\mathsf{old}}$ matches what it holds, so nobody relaying the upload can change its contents. An upload carries no time: once a courier has let a backup expire, whoever kept the first upload and those after it can replay the chain, which restores an older backup, as a courier serving an old backup would. A wallet keeps collecting the mailbox of every address it has issued other than deposit addresses, replaced cards and settled requests included, since a contact may still pay an old card and a payer may pay a request late or twice. A card names one courier, and a wallet collects only at the couriers it uses, of which it may use several. A payer still holding a card that names a courier the wallet has left posts where nobody collects, so leaving a courier risks the payments sent there. Deposit addresses are public on L1 and nobody holds their openings, so collecting their mailboxes would only show the courier which deposits are the wallet’s; the wallet finds deposits on L1 instead (see [Deposits](#deposits)). The backup records the number $n$ of addresses the wallet has issued, and which of them are deposit addresses. A wallet restored from it collects the mailboxes of addresses $0$ to $n+1$: two beyond the backup, so that up to two cards revealed after the last upload are still found. A card revealed beyond those before the next upload is not collected after a restore, and payments to it go unnoticed.

A post carries the mailbox opening of the address it is posted to, which the courier checks, and no signature, since payers may be anonymous; a bare address found elsewhere, such as in a deposit, does not suffice to post. The courier’s reply to a post does not say whether it already held the same message, which would tell the sender whether an earlier copy had been read and deleted.

**Contact cards.** A contact card is a signed request for any amount, marked as a card by its type 9 record and carrying the ML-KEM key of its address in its type 14 record, on an address its owner keeps for one contact or, for the **public card**, for people it has not yet met. A wallet has one public card at a time and may move it to a fresh address, for instance after spam; cards shared before then go stale. A first message to a public card is an [introduction](#courier-messages); from then on each side gives the other a card of its own for that relationship, so that a card passed on does not identify the wallet’s other cards. Contacts who both hold the public card, or whom the wallet has both paid (see [Security considerations](#security-considerations)), can still link it, as can a courier unusual enough to identify the wallet. A wallet names a sender only by the card of the contact whose key authenticated the message. It takes only a marked request as a card: an any-amount request with no memo names nothing more, and its owner reads no introductions posted to it.

<a id="courier-messages"></a>

#### Courier messages

Everything a wallet sends through a courier is a **courier message**: an introduction, a coin handoff (which may carry a **note** from its payer, at most 2048 bytes and opaque to the wallet, which the payee keeps with the coin: what a service paid this way, such as the Lightning payout service, needs to know about the payment; where the payee's request carries its account identity, the coin's recipient may instead be derived from the note, as $\mathsf{H}_{\mathsf{bid}}(\mathsf{id},r)$ with $r$ a domain-separated hash of the exact note bytes, which the payee opens with those bytes), a payment request, the cancellation or decline of a request, a contact update, or a rotation acknowledgement. Each message is encrypted with HPKE ([RFC 9180](https://www.rfc-editor.org/rfc/rfc9180)) to the mailbox key $Q_R$ of the recipient’s address $b_R$, and posted to that address’s mailbox $\mathsf{mailbox}_R=\mathsf{H}_{\mathsf{addr}}(Q_R,b_R)$ as

$$
\mathsf{enc}\,\|\,\mathsf{ct},
$$

the HPKE encapsulated key and ciphertext of a single-shot seal; an introduction and its acceptance come behind an ML-KEM ciphertext (see **Contact key** below). The message’s kind, sender and contents are inside $\mathsf{ct}$; the courier sees only its size, which can reveal its kind. The cipher suite is the one Bitcoin applications already use, for instance BIP 77’s asynchronous Payjoin, and that the `bitcoin-hpke` library implements:

* KEM: DHKEM(secp256k1, HKDF-SHA256), as specified in [draft-wahby-cfrg-hpke-kem-secp256k1](https://datatracker.ietf.org/doc/draft-wahby-cfrg-hpke-kem-secp256k1/); KDF: HKDF-SHA256; AEAD: ChaCha20-Poly1305.
* An x-only key such as $Q_R$ or $Q_S$ stands for the point with even $y$, as in BIP340, and its secret is negated where needed to match.
* $\mathsf{info}=\mathsf{H}_{\mathsf{env}}(\mathsf{hrp}\,\|\,\mathsf{version}\,\|\,\mathsf{purpose}\,\|\,\mathsf{mailbox}_R)$, where $\mathsf{hrp}$ is the network’s request prefix, length-prefixed, $\mathsf{version}$ the byte `1` for a courier message or a handoff attribution and `0` for a courier’s list response, whose format the contact key did not change, and $\mathsf{purpose}$ the byte `0` for a courier message, `1` for a courier’s list response, or `2` for handoff attribution; the associated data is empty. HPKE itself binds the mode, $\mathsf{enc}$, and the recipient’s and, in authenticated mode, the sender’s public keys.

The suite is not key-committing, and need not be: a recipient opens a mailbox’s messages only under that address’s mailbox key and, as senders, the card keys of the one contact the mailbox is kept for (see below).

There are two modes:

* **Base mode** seals introductions (in its $\mathsf{PSK}$ variant, under the introduction key below; they carry their own authentication, below), coin handoffs and courier list responses to the recipient. Only the recipient can decrypt the envelope, which names no sender.
* **Authenticated mode** seals contact control messages and the optional attribution inside a coin handoff. The sender uses its current card for contact control messages, the card an introduction was sent to for accepting it, or the card being replaced for announcing a rotation. For handoff attribution it uses the last card the peer acknowledged, so a payment can be attributed even if it arrives before the rotation update. The recipient opens control messages only on a mailbox kept for that contact, under its current card key, with the exact-rotation replay exception below. The recipient may verify handoff attribution under the contact’s current and earlier card keys. It tries no contact key on a mailbox kept for someone else. HPKE authentication provides no transferable evidence of the sender, though signed requests and cards inside an envelope remain verifiable independently.

Between contacts, authenticated mode is HPKE’s $\mathsf{AuthPSK}$ mode: the envelope is sealed under the sender’s card key and a 32-byte pre-shared key, with the ASCII bytes `scsv/contact-key` as its $\mathsf{psk\_id}$. The pre-shared key is the **contact key** the pair agrees (below), from the acceptance on. A recipient opens no contact control message and verifies no handoff attribution from a contact without it. The attribution inside an introduction, whose sender is no contact yet, uses $\mathsf{AuthPSK}$ under the **introduction key** (below), and an introduction itself base mode’s $\mathsf{PSK}$ variant under the same key; both take the same $\mathsf{psk\_id}$. The attribution inside a carded handoff uses HPKE’s $\mathsf{Auth}$ mode, with no pre-shared key.

The outer envelope does not carry its mode. A wallet first tries base mode, then checks contact authentication only where the mailbox has a contact assignment, and last, on any of its mailboxes, reads an entry of at least 1088 bytes as an ML-KEM ciphertext followed by an introduction (below). The courier can infer relationships from mailbox use, message sizes and network origins.

**Contact key.** A contact pair agrees its key with ML-KEM-768 in the introduction and its acceptance. Let $I$ be the introducer, holding the card $C$ of the acceptor $A$ (its public card, or a card given with a payment), and $C_I$ the card $I$ keeps for $A$; let $\mathsf{ek}_C$ and $\mathsf{ek}_I$ be the ML-KEM keys those cards carry, and $\mathsf{mailbox}_C$ and $\mathsf{mailbox}_I$ their mailboxes.

1. As it adds $A$, $I$ encapsulates to $\mathsf{ek}_C$ once, which gives a ciphertext $\mathsf{ct}_I$ and a secret $\mathsf{ss}_I$, and derives the introduction key $$K_{\mathsf{intro}}=\mathsf{H}_{\mathsf{intro}}(\mathsf{mailbox}_C\,\|\,\mathsf{ek}_C\,\|\,\mathsf{ct}_I\,\|\,\mathsf{ss}_I).$$ It keeps $\mathsf{ct}_I$ and $K_{\mathsf{intro}}$ while $A$ has not accepted, and posts every introduction to $A$ as $\mathsf{ct}_I\,\|\,\mathsf{enc}\,\|\,\mathsf{ct}$ to $\mathsf{mailbox}_C$, sealed to the key of $C$ under $K_{\mathsf{intro}}$, carrying $C_I$.
2. $A$ decapsulates $\mathsf{ct}_I$ with the secret key of $\mathsf{ek}_C$, derives $K_{\mathsf{intro}}$ and opens the introduction; one that does not open so, or opens in base mode without a pre-shared key, is no introduction it takes. To accept, $A$ encapsulates to $\mathsf{ek}_I$, which gives $\mathsf{ct}_A$ and $\mathsf{ss}_A$, and derives the contact key $$K=\mathsf{H}_{\mathsf{contact}}(K_{\mathsf{intro}}\,\|\,\mathsf{mailbox}_I\,\|\,\mathsf{ek}_I\,\|\,\mathsf{ct}_A\,\|\,\mathsf{ss}_A),$$ which it holds from then on. Its acceptance, a contact update carrying the card it keeps for $I$, is posted as $\mathsf{ct}_A\,\|\,\mathsf{enc}\,\|\,\mathsf{ct}$ to $\mathsf{mailbox}_I$, sealed under the key of $C$ and $K$.
3. $I$ decapsulates $\mathsf{ct}_A$ with the secret key of $\mathsf{ek}_I$, derives $K$ from the $K_{\mathsf{intro}}$ it kept, and opens the acceptance under the key of $C$ and $K$. It applies the acceptance as $A$’s first update, keeps $K$, drops $\mathsf{ct}_I$ and $K_{\mathsf{intro}}$, and owes $A$ an update, its first message under $K$.

Only the holder of the secret key of $\mathsf{ek}_C$ derives $K_{\mathsf{intro}}$, so only it reads an introduction and derives $K$: an acceptance that opens under $K$ shows that its sender holds the ML-KEM key of the card $I$ added, and $I$ takes the card it carries at once. $I$ shows that it holds the secret key of $\mathsf{ek}_I$ with its first message under $K$, which confirms the acceptance to $A$ and needs nothing more of $A$. Every introduction $I$ sends $A$ goes behind the same $\mathsf{ct}_I$, so the acceptance of whichever one $A$ read opens under the $K_{\mathsf{intro}}$ $I$ kept. Where introductions from $C_I$ reached $A$ at several of its cards, $A$ seals its acceptance once under each, behind the one $\mathsf{ct}_A$ and under the $K$ derived from the introduction key of the newest introduction found at that card. $A$ takes the first such $K$ as the pair’s, and while its acceptance is unconfirmed opens $I$’s messages under any of them; the one they open under is the pair’s from then on. An introduction from $C_I$ that reaches $A$ again before the acceptance is confirmed is answered with the acceptance under that card sealed afresh, behind the same $\mathsf{ct}_A$. The contact key does not change when either side moves to a new card. Each side keeps it in its backup; it is not derived from the seed alone.

Leaking a sender’s card key reveals none of the messages it sent, since the ephemeral key behind each $\mathsf{enc}$ is discarded. A card key is also the key its owner receives under: its leak reveals the coin handoffs sent to that card, and not the introductions sent to it or what a contact sent to it under the contact key, nor does it let its holder forge a contact’s messages or move the relationship to a card of its own. Every card key derives from the seed and the backup holds every contact key, so a leaked seed reveals every message the wallet received.

**Direct handoff files.** A detached handoff is the ASCII prefix
`glass-handoff-v1:` followed by lowercase hexadecimal for
`salt ‖ selector ‖ enc ‖ ct`. Imports also accept a single trailing LF or
CRLF, so a redirected CLI export can be passed directly to either wallet.
The salt is 16 fresh random bytes and the selector is the 32-byte BIP340
tagged SHA-256 hash with tag `scsv/direct-selector/v1` of the 32-byte
deployment `NetworkId`, the recipient's 32-byte mailbox and the salt, in that
order. The receiver matches
the selector against the mailboxes it issued on its current network. Someone who
already knows a mailbox can test whether the file targets it. The salt prevents
using the selector as a stable mailbox name. The file size and the fact that it
contains a handoff remain visible.

The cipher suite and plaintext message encoding are those of a courier coin
handoff. The outer base-mode HPKE `info` uses the same network, mailbox and
salt preimage with tag `scsv/direct-handoff/v1`. Optional inner attribution
uses `scsv/direct-attribution/v1` and the usual hash of the wire-encoded
handoff. The receiver requires the coin's recipient to equal the address of the
mailbox that opened the envelope and then checks the coin as usual. The envelope
`enc ‖ ct` is at most 512 KiB. Direct imports require this sealed format.

The messages are:

* **Introduction:** to a public card, sealed in base mode under the introduction key, behind the introducer’s ML-KEM ciphertext (see **Contact key** above): the sender’s card for the recipient, optionally a signed request it asks the recipient to pay, and an attribution: a separate authenticated HPKE seal with purpose `2`, under the key of the card the introduction carries and the introduction key, whose plaintext is the protocol byte-string hash of the wire-encoded card and request. The recipient accepts an introduction only if the attribution opens under that card’s key, so a request is provably from whoever holds the card it carries and nobody can attach a request to another’s card; this shows possession of the card’s key, not who the holder is. The wire encoding of `Introduction` is the card text, an optional request text and the attribution bytes. The courier sees only the envelope. A sender can thus ask someone who has not accepted it, with the request inside its introduction; adding a contact alone sends nothing. Until the recipient accepts, the request is one from that card’s holder and not from a contact; accepting makes it a request from the new contact. The recipient’s user decides whether to add the contact, and accepts with a contact update to the card the introduction carried, authenticated under the public card the introduction was sent to and the contact key, behind the acceptor’s ML-KEM ciphertext, and carrying the card the wallet now keeps for the introducer. The introducer applies it as that contact’s first update.
* **Carded handoff:** a coin handoff from a payer that chooses to share a card (off by default, and only to a payee that is no contact): the handoff, the payer’s card for the payee, and an attribution as for an introduction, a separate authenticated HPKE seal with purpose `2` under the key of that card whose plaintext is the protocol byte-string hash of the pair (hash of the wire-encoded handoff, card text). The recipient credits the coin as for any handoff, and keeps the card only if the attribution opens under that card’s key, so a card is never attached by someone who does not hold its key; this shows possession of the card’s key, not identity. The card’s address takes introductions like a public card, so the payee can add the payer as a contact and ask it for a payment.
* **Coin handoff:** the [coin](#4-coins) and the receipt of its sigil, or a coin with its publication proof or with a prepare proof of $f=\mathsf{true}$, posted to the mailbox of the address the coin pays. The outer handoff is sealed in base mode. When the payer opts in to attribution, it includes a separate authenticated HPKE seal with purpose `2`, under its card key and the pair’s contact key, whose plaintext is the protocol byte-string hash of the wire-encoded handoff. The recipient can credit the handoff using the receiving mailbox key and the ordinary coin checks, even without a matching contact assignment after restore. Successful verification of the inner seal adds attribution.
* **Request:** a signed [payment request](#invoices-and-payment-requests), authenticated, from one contact to another. This and the messages below are sealed under the pair’s contact key.
* **Request cancellation:** names the request hash of a request its sender sent earlier, which the recipient then no longer offers to pay. A wallet keeps the request hashes of requests it has paid, dismissed or seen cancelled, and ignores a request that arrives again, such as a copy the courier posts twice; a payee that wants paying again sends a new request, with a new nonce.
* **Request decline:** names the request hash of a request the recipient sent the sender, which the sender dismissed; the requester shows it as declined, never paid. A requester accepts it only for a request it sent that contact, and a request already paid or cancelled stays so.
* **Contact update:** the sender’s card for the recipient, including its courier if it names one, authenticated under the sender’s current card, and the time it was sent, in seconds, later than that of any update the sender sent that recipient before. An update that only changes the courier keeps the card; the sender moves to a card on a fresh address only when its user asks, for instance after a key leak. The recipient applies an update whose time is later than that of the last one it applied, and one carrying a new card makes that card current. Older updates and exact replays do not change the card. A card naming no courier tells the recipient to pay the sender by handing the coin over directly and to send it no courier messages, until a later update names a courier; the sender still receives the recipient’s messages, at the courier of the recipient’s card. Its user sees the change in the activity and may also edit a contact by hand. The wallet keeps earlier card keys for handoff attribution and keeps collecting its earlier card mailboxes. A restored wallet sends each contact a fresh update. If its backup predates an acknowledged rotation, the contact may already require a key the restored wallet no longer associates with that relationship. A fresh introduction can establish a new relationship.
* **Card rotation acknowledgement:** after durably applying a new card for an established contact, the recipient sends the new card's mailbox $\mathsf{H}_{\mathsf{addr}}(Q,b)$, not its address $b$, and the update time to the new mailbox in authenticated mode. The rotating wallet saves the new mailbox and exact update before sending. It retries until it records a matching acknowledgement, or receives a payment request, cancellation or decline authenticated by the peer at the new mailbox. The wallet keeps polling the previously advertised and pending routes during the exchange. It can advertise a replacement courier while waiting for confirmation. A repeated update under the previous card key can elicit another acknowledgement at the current courier only if it matches the last applied rotation exactly. Both peers need a courier for the exchange.

#### Deposits

A deposit is credited by whoever owns the address in its $\mathsf{OP\_RETURN}$, so a wallet is involved on the receiving side even when the depositor is a plain L1 wallet. A deposit output with a malformed $\mathsf{OP\_RETURN}$, or naming an address nobody owns, is unrecoverable. A wallet that is itself the depositor constructs the deposit transaction rather than handing the user a bridge address to pay.

A deposit is public on L1, as in any transparent-to-shielded transfer. The receiving wallet therefore hands out a fresh diversified address for every expected deposit and never reuses it in an ordinary invoice. It discovers deposits by watching L1 for $\mathsf{BRIDGE\_SCRIPT}$ outputs naming its addresses, scans for them on recovery from seed, and checks the deposit coin itself.

#### Withdrawals

A paid withdrawal is public on L1. The wallet uses a fresh salt and a script it will not reuse. Before $\mathsf{Send}$, it checks the bridge’s conditions on $s$ and $v$ (see [Bridge](#bridge)); a coin that violates them is spent but unpayable. The wallet retains the opening with the leaf because it cannot derive it from the seed.

Once it has the receipt, the wallet sends the claim to the bridge and verifies the acknowledgement under its pinned bridge key. It reports the withdrawal as acknowledged while it holds a valid acknowledgement, and as paid once an L1 transaction carrying the withdrawal key pays $s$.

#### Signing and retries

The client catches its account up with $\mathsf{Exclude}$ and anchors each sigil at the account anchor $\ell_t$ that leaves. Consensus accepts it only in a block $n$ with $1\le n-t\le A\le B$, so a published sigil always satisfies the bound $\mathsf{verifySigil}$ checks, and $\pi_{\mathsf{prep}}$ never needs fresher evidence.

**Unsigned recovery.** The current wallet can roll back an interrupted payment or withdrawal if the attempt record remains and the only changes to the account apart from ledger catch-up are the attempt’s unsigned sends. It restores the saved account state and proof, removing those transfers and their coins, including the withdrawal record if present. An attempt that returned with its coin still in the wallet can be continued by publishing it.

**Signed sigils.** A publication key has at most one live sigil. While it is live, a retry uses the identical signed bytes. The wallet records those bytes durably before submitting them. To discard a signed candidate for replacement, the wallet needs both of the following at an authenticated ledger tip:

* The old anchor is at least $A$ blocks behind the tip, so the next publication block is past the sigil’s admissible interval.
* A verified range proves the nullifier absent in every block after the sigil’s anchor through that tip. Before re-signing, the wallet also establishes lifetime exclusion from the account anchor through the same tip and catches up with $\mathsf{Exclude}$.

A submission timeout, a publisher’s stale-anchor response or a bridge’s expired-claim report alone is insufficient. If the exact sigil has already landed, the wallet applies [$\mathsf{Ratchet}$](#4-ratchet) to the state it committed.

**Replacement and retry.** Publication retry and wallet maintenance can replace a proven-dead sigil. The wallet discards the old sigil and its receipt. Every original coin stays pending with its existing debit. The wallet runs $\mathsf{Prepare}$ at the new anchor, signs under the same key and saves the replacement before submitting it. The sender gives each recipient an updated handoff when retrying delivery. For a withdrawal this means retrying the claim for the same coin. Historical exclusion prevents a later publication under the same key from being accepted as another valid finalisation.

#### Confirmations

The wallet accepts a receipt only if it verifies under the receipt key it pins and over its exact live sigil. It keeps the receipt with that sigil and reports the payment as preconfirmed only while it holds one. A sigil found already in the ledger, after a submission whose answer was lost, has no receipt and is not reported as preconfirmed. It reports the payment as L2-confirmed once a publication proof for its sigil verifies under an authenticated ledger root.

A receiving wallet verifies the prepare proof, the coin’s membership at an index below the pending count it states, and the receipt over the prepared sigil under its pinned receipt key. It authenticates the sigil’s anchor $\ell_t$ as a ledger root of its own network (see [Root authentication](#root-authentication)). One receipt key may serve several networks, so the receipt’s signature alone does not say which network the promise was made on, and the prepare proof does not authenticate its anchor: only the authenticated root shows that the promise was made on the recipient’s network. It checks that the coin pays an address the wallet issued, the one whose mailbox it arrived on if it came through a courier, and that the coin has not already been received. It runs the cheap checks first, so that junk posted to its mailboxes costs little to refuse: it opens the envelope, verifies the receipt, checks the recipient and that the coin is new, then checks the membership opening, and verifies $\pi_{\mathsf{prep}}$ last. It caches a verified $\pi_{\mathsf{prep}}$ by its sigil, so a later handoff on that sigil needs no proof work: it checks that handoff’s membership under the cached $R$ and $N$, and refuses one whose prepare proof differs, and remembers a proof that failed by its hash, so an identical copy is refused at once; it may bound that set, forgetting the oldest. A coin handed over with its publication proof, or with a prepare proof of $f=\mathsf{true}$, has no receipt: the wallet checks its recipient, that the coin is new, and that its time is authenticated before checking it. It never rejects a sigil for one failed proof: anyone holding that sigil’s receipt, such as another of its recipients, could otherwise attach it to junk and block the genuine handoff. It reports the incoming payment as preconfirmed while it holds one, and as received once $\mathsf{Receive}$ credits the coin.

### Security considerations

Clients verify every proof they accept; proof-serving services are not trusted for correctness. The protocol still relies on three parties:

* **[Validator](#validator).** Light clients trust it to enforce the consensus rules and build the accumulator behind the roots it signs, and never to sign two roots at one height. Under validator sequencing they also trust it to post every block it signs to the DA layer. Full nodes reject an invalid sigil and recompute every deposit sigil from L1. Two signed roots at one height are transferable evidence of equivocation. A withheld block shows only as its absence from L1 (see the trust note under [L2 blocks and sequencing](#l2-blocks-and-sequencing)). No penalty in this version.
* **Admitting party** (see [Preconfirmations](#preconfirmations)). Trusted to publish each receipted sigil before its anchor expires. For anchor height $a$, the deadline is $a+A$. A receipt, an authenticated root at that height, and an exclusion proof covering $(a,a+A]$ demonstrate a broken promise. A proof of a different sigil published under the same nullifier in that interval also suffices. This version defines no penalty.
* **[Bridge](#bridge).** Trusted with custody of the deposited BTC and to pay every withdrawal it acknowledged. The acknowledgement and the coin show an unpaid claim, and L1 alone shows a withdrawal key paid twice or outflow exceeding inflow. No penalty in this version; the multisig limits what one signer can do.

A signed root authenticates the validator’s history; full nodes check its consensus validity, while light clients trust the validator (see [Root authentication](#root-authentication)). A receipt promises inclusion but does not authorise an account transition. Recipients check self-contained coins and need no further sender participation after the handoff.

On privacy, the DA layer shows each sigil’s publication key, commitment and anchor and nothing of the state. A recipient learns what its coin exposes: the sender’s pending root $R$, its count $N$, the sigil digest and its anchor or the finalisation, the coin’s time, and the path of its own leaf. Recipients can compare $R$, $N$ and the time to recognise coins paid in the same finalisation. The pending tree is emptied at every finalisation, so its roots and paths do not link two finalisations of one account (see [Prepare](#1-prepare)). The rest of the sender’s state, including its account anchor before it caught up, stays private. Deposits and withdrawals are public on L1, so the wallet never reuses a deposit address or a withdrawal script (see [Wallet](#wallet)).

The bridge learns the coin and its prepare proof’s statement; the payout reveals $s$ and $v$. The commitment $w$ is never opened on the ledger, so it provides no public link between the coin and payout.

**Quantum adversaries.** Mailbox keys are secp256k1 keys, which a quantum computer would break, and a courier sees the key of every mailbox it holds. An introduction, and what a contact pair sends each other under its contact key, stay confidential against such an adversary, including one that recorded the traffic earlier: reading them takes the secret of an ML-KEM key. Nor can it forge an acceptance or a message under a contact key, which takes the secret of the ML-KEM key of one of the pair’s cards. Everything else in this section’s scope is not protected: a coin handoff is sealed to a secp256k1 key alone, so recorded ones can be read later; and the attribution of an introduction or a carded handoff, request and card signatures, mailbox access and backup uploads can be forged by whoever breaks the key. Such an adversary can therefore introduce itself under another’s card, with a request of its own, though it derives no key of the pair the acceptor then shares with that card’s owner. A card’s ML-KEM key is only as authentic as the card’s signature, so the protection holds for a card a wallet obtained from its owner, not for one such an adversary could replace on its way. Such an adversary can still keep a pair from completing its exchange, by deleting what a mailbox whose key it broke holds; it cannot complete one in the card owner’s place. The ML-KEM-768 keys and the 128-bit seed bound the strength of the contact key. The validator’s, publishers’ and accounts’ signatures are outside this paragraph (see [Future work](#future-work)).

A [courier](#courier) cannot read courier messages, but sees every mailbox’s address and opening, the size and time of every post, read and delete, and every client’s network origin. A wallet collects all its addresses from its courier and keeps its backup there under one key, so the courier can link the wallet’s addresses, including the cards it keeps for each contact, and the wallets that post to them. An operator that also runs the publisher or a vRPC can tie a payment’s sigil to both its parties. Hiding this needs network-level anonymity, which this version does not provide. A payee can associate an anonymous handoff with an authenticated sender when it can link that payment to an attributed handoff. Pending trees give no such association across finalisations.

## Future work

* Fork recovery and account migration between ledger histories.
* Removing the trusted validator by replacing root-signature trust with chain-state proofs.
* Post-quantum nullifier schemes and analysis of their security properties.
* BTC-collateralised flatcoins and a BitVM Argo bridge.
* Formal verification, including Lean.
* Atomic swaps, payment channels, and timelocks.
* Penalising broken preconfirmations, e.g. via Bitcoin staking.
* Penalising validator equivocation and withholding of signed L2 blocks.
* Further reducing the wire size of sigil anchors.
* **L1 deposit overflow.** Before enabling L1 deposits, support building a full 4,096-coin [deposit tree](#deposit-account) and verifying its inclusion proofs. Define a deterministic rule for every qualifying [deposit output](#deposit-coin) beyond that capacity, including how its value is credited or how the BTC can be recovered. The demo credits only the configured [genesis deposit](#genesis-deposit).
* Deposits and forced inclusion under validator sequencing. Both need each L2 block to name the L1 height it was built against: an *L1 origin*, never decreasing and below the block’s L1 confirmation height. Advancing it is an obligation. The block that advances it past an L1 block must take in that block’s deposits and any sigils posted directly to it, in L1 order. Consensus also bounds how far the origin may trail L1. This also needs a rule that stops the validator from letting a forced sigil’s anchor go stale by producing L2 blocks faster than it advances the origin.

* Multisig via FROST.
* Forward secrecy for recipients of courier messages, which needs interactive key ratchets.
* Sealing coin handoffs against a quantum adversary, which needs an ML-KEM key in every request, not only in cards, and post-quantum signatures for requests, cards, mailbox access and backups.
* Padding courier messages so that their sizes do not reveal their kinds.
* Network-level anonymity towards couriers, so that a courier cannot link the addresses one client collects or posts to.
* Limiting spam to mailboxes, which accept posts from anyone. A sender holding one genuine receipt can still make a wallet verify a proof for each distinct junk handoff.
* Proving ownership of an address in zero knowledge instead of revealing its mailbox opening.
* Wallets on several devices, whose contact updates could fork.
