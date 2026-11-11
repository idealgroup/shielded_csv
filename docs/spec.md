# Shielded CSV protocol specification

*Authored by: https://ideal.group/*
*Last revised: 11 Nov 2026*

Shielded CSV is a private payments protocol designed for high throughput and low latency. Accounts keep their state and validity proofs off-chain and exchange coins directly. Each account finalises its state by publishing a short commitment on-chain, preventing it from finalising conflicting histories.

BTC enters through L1 deposits, which consensus finalises as outgoing coins of a public deposit account. The bridge holds the deposited BTC.

This document specifies a minimum viable Shielded CSV metaprotocol on Bitcoin. It treats cryptographic primitives, including zk-SNARKs, as black boxes.

Read the [Overview](#overview) for the concepts and payment flows, then the [Specification](#specification) for the data structures and ledger rules. The [Relations](#relations) define the proof constraints; both Specification and Relations are normative. [Operation](#operation) explains how nodes and wallets use them, including trust assumptions, and [Future work](#future-work) lists unresolved extensions.

## Overview

Begin with [accounts and coins](#accounts-and-coins) to understand private state and value transfers, then [sigils and finalisation](#sigils-and-finalisation) to see how that state is committed on-chain. The [payment](#payment-flow) and [deposit](#deposit-flow) flows put these concepts together. Use the [notation guide](#notation-guide) as a reference for the formal sections.

### Accounts and coins

An account’s state is private to its owner. It holds a balance, the coins received, the coins sent, and a proof that every transition producing it was valid. Transitions happen off-chain. $\mathsf{Send}$ debits the balance and appends an outgoing **coin**, a value addressed to a recipient. $\mathsf{Receive}$ credits a coin once a **coin proof** shows that it lies in a sender state that has been finalised. The proof travels with the state and is extended at each transition, so a recipient verifies one proof rather than the sender’s history.

Consensus prevents an account from finalising conflicting states and spending the same balance twice. An account may perform multiple off-chain transitions between finalisations. It finalises the resulting state by publishing a **sigil** that nullifies its previously finalised state and commits to the new one.

### Sigils and finalisation

An outgoing coin becomes receivable once the sender proves that its state was finalised. To finalise again, the account must publish under a key that has not appeared on-chain since its last finalisation.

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

The state $\Sigma_i=\sigma_{i,j_i}$ is the state committed by the published sigil. The double arrow denotes $\mathsf{Ratchet}$. It verifies finalisation and advances the account’s keys and anchor.

The diagram shows two successive finalisations, their committed states and sigils, and the ratchets that follow.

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
  {$\sigma_{1,m}$\\[3pt] \begin{tabular}{@{}l@{}}\scriptsize$\mathsf{anchor}=\ell_0$\\\scriptsize$\mathsf{pubkey}=P_1$\\\scriptsize$\mathsf{nullifier}=P_2$\end{tabular}};
\node[state, e2] (s21) at (5.2, 0)
  {$\sigma_{2,1}$\\[3pt] \begin{tabular}{@{}l@{}}\scriptsize$\mathsf{anchor}=\ell_1$\\\scriptsize$\mathsf{pubkey}=P_2$\\\scriptsize$\mathsf{nullifier}=P_3$\end{tabular}};
\node (dots) at (8.3, 0) {$\cdots$};
\node[state, e2] (s2n) at (11.4, 0)
  {$\sigma_{2,n}$\\[3pt] \begin{tabular}{@{}l@{}}\scriptsize$\mathsf{anchor}=\ell_1$\\\scriptsize$\mathsf{pubkey}=P_2$\\\scriptsize$\mathsf{nullifier}=P_3$\end{tabular}};
\node[state, e3] (s31) at (16.6, 0)
  {$\sigma_{3,1}$\\[3pt] \begin{tabular}{@{}l@{}}\scriptsize$\mathsf{anchor}=\ell_2$\\\scriptsize$\mathsf{pubkey}=P_3$\\\scriptsize$\mathsf{nullifier}=P_4$\end{tabular}};

% ---------------- Committed states ----------------
\node[final, c1] (S1) at (0, 3.3)
  {$\Sigma_1=\sigma_{1,m}$\\[3pt] \begin{tabular}{@{}l@{}}\scriptsize$\mathsf{anchor}=\ell_0$\\\scriptsize$\mathsf{pubkey}=P_1$\\\scriptsize$\mathsf{nullifier}=P_2$\end{tabular}};
\node[final, c2] (S2) at (11.4, 3.3)
  {$\Sigma_2=\sigma_{2,n}$\\[3pt] \begin{tabular}{@{}l@{}}\scriptsize$\mathsf{anchor}=\ell_1$\\\scriptsize$\mathsf{pubkey}=P_2$\\\scriptsize$\mathsf{nullifier}=P_3$\end{tabular}};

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
\node[lbl, align=center] at (8.3, 1.45) {Send, Receive,\\Update ledger state};

\draw[edge] (s2n.north) -- (S2.south) node[midway, right=3pt, lbl] {finalise};
\draw[edge] (S2.north) -- (X2.south) node[midway, right=3pt, lbl] {sign and publish};
\draw[edge] (X2.east) -| (14.6, 0) -- (s31.west);
\node[lbl, anchor=east] at (14.45, -0.7) {Ratchet};
\node[lbl, align=left, anchor=west] at (14.7, 1.4) {verifies $\Pi_2$ under $\ell_2$};

\end{tikzpicture}
$$

Borrowing from the [Tachyon](https://tachyon.z.cash/) design, consensus prunes historical sigil data. It guarantees nullifier uniqueness only within a recent window. For older sigils, clients obtain exclusion proofs from other services, such as a verifiable RPC (vRPC).

### Payment flow

Suppose Alice pays Bob. Alice creates a coin addressed to Bob and debits her private balance. After publishing a sigil committing to that state, she ratchets her account and sends Bob the coin and its proof. Bob verifies the proof and credits his balance.

> **Send** (create coin) → **Publish** (commit to state) → **Ratchet** (verify finalisation) → **Receive** (verify proof and credit balance)

1. The sender constructs outgoing coins using $\mathsf{Send}$.
2. The sender obtains an exclusion proof for its publication key through Shielded CSV height $t$, covering the interval from its account anchor through $t$, inclusive.
3. The sender publishes its sigil within $B$ blocks of the exclusion proof end range, i.e. at height $n$, where $1\le n-t\le B,$ and obtains a publication proof.
4. The sender executes $\mathsf{Ratchet}$, verifying publication and exclusion proofs.
5. The sender constructs a coin proof establishing that the outgoing coin belongs to the finalised account.
6. The sender sends the coin and its proof to the recipient out-of-band.
7. The recipient verifies the coin proof, checks that it is addressed to him and that he has not received it before, and credits the coin’s value using $\mathsf{Receive}$.

### Deposit flow

BTC enters Shielded CSV through an L1 transaction paying $\mathsf{BRIDGE\_SCRIPT}$. Since L1 Bitcoin is also the DA layer, consensus sees the deposit in the block that confirms it. For every such block, consensus builds a deposit account whose outgoing coins are the block’s deposits, and inserts a deposit sigil finalising it. The deposit account’s key is a nothing-up-my-sleeve point, so the account is public and nobody else can publish for it.

1. The recipient hands the depositor a 32-byte address, through an invoice or otherwise.
2. The depositor broadcasts a transaction with an output paying $\mathsf{BRIDGE\_SCRIPT}$ and an $\mathsf{OP\_RETURN}$ output carrying that address.
3. The transaction confirms in DA block $n$, at Shielded CSV height $h$. From the ledger root $\ell$ at height $h-1$ and the block’s deposit outputs, consensus builds the deposit account state $\Sigma_{\mathsf{dep}}$ and places its deposit sigil first in the leaf for $h$. The validator signs a ledger root $\ell_{\mathsf{pub}}$ covering that leaf.
4. Someone rebuilds $\Sigma_{\mathsf{dep}}$ from $\ell$ and the block’s deposit outputs, obtains the deposit sigil’s publication proof from any full node or vRPC, and constructs the deposit coin proof for the coin.
5. The recipient’s account verifies the coin proof and credits the coin using $\mathsf{Receive}$.

Anyone can construct the deposit coin proof from public data; the recipient needs its outpoint and address opening to recover and credit it. Full nodes recompute each deposit sigil from L1, detecting fabricated, inflated or omitted deposits. Anyone can also check that total credited deposits do not exceed payments to $\mathsf{BRIDGE\_SCRIPT}$.

### Notation guide

| Symbol or term | Meaning |
| --- | --- |
| $\sigma$, $\sigma'$ | Input and output account states of a transition |
| $\Sigma$ | Account state committed by a sigil |
| $\xi$ | Sigil: publication key, state commitment, sigil anchor and signature |
| $\mathsf{cm}(\Sigma)$ | Hiding, binding commitment to the complete state |
| $\ell$; $h(\ell)$ | Ledger root; height of its newest MMR leaf |
| Account anchor | Ledger root of the account’s last finalisation, or its genesis root; starts the exclusion interval |
| Sigil anchor | Recent ledger root limiting the blocks in which consensus may accept the sigil |
| Coin anchor | Sender account’s finalisation root, or a deposit sigil’s publication root |
| $\Pi_{\mathsf{pub}}$; $\Pi_{\mathsf{excl}}$ | Publication and exclusion proofs |
| $\pi_{\mathsf{hist}}$; $\pi_c$ | Ledger-history proof and coin proof |
| $N$; $i$ | Sent-coin accumulator length; zero-based coin index |
| $A$; $B$ | Maximum sigil-anchor age and nullifier uniqueness window, in Shielded CSV blocks; $A\le B$ |

## Specification

The specification first defines the [data structures](#data-structures) used in payments, then the [ledger](#ledger) that records their finalisation. Read these definitions before the proof relations; return to the field descriptions and parameters as needed.

### Data structures

The definitions begin with the [account](#account) and its [ID](#id), [addresses](#address) and [coins](#coin). These describe the private state and the value an account sends or receives. The [sigil](#sigil), its [signature](#signature) and the [sigil bundle](#sigil-bundle) describe what is published.

The [deposit coin](#deposit-coin), [deposit account](#deposit-account) and [deposit sigil](#deposit-sigil) show how L1 deposits fit the same model. [Invoices and payment requests](#invoices-and-payment-requests) define what a recipient gives a payer, and [integer bounds](#integer-bounds) apply throughout the protocol.

#### Account

The plaintext account state is not published on-chain. A hiding, binding commitment to the complete account state is published as part of its sigil. Commitment openings, including blinding randomness, remain private.

The account fields are grouped below.

**Identity and keys**

| Field | Meaning |
| --- | --- |
| $\mathsf{id}$ | Long-lived account identifier. |
| $\mathsf{pubkey}$ | Ephemeral publication key used for the account’s next finalisation. |
| $\mathsf{nullifier}$ | Ephemeral public key that becomes $\mathsf{pubkey}$ after the next successful finalisation. |

The client generates fresh nullifier keys. Random sampling is a key-generation requirement, not a property established by a circuit.

**Ledger roots**

| Field | Meaning |
| --- | --- |
| $\mathsf{anchor}$ | Ledger root of the account’s most recent successful finalisation. Before the first finalisation, it is the ledger root bound by $\mathsf{id}$. |
| $\mathsf{ledgerState}$ | Latest ledger root incorporated into the account’s proved state. |

**Balance and coins**

| Field | Meaning |
| --- | --- |
| $\mathsf{balance}$ | Integer balance, bounded by $\mathsf{MAX\_MONEY}$. |
| $\mathsf{receivedCoins}$ | Root of an authenticated map of received coins, keyed by $\mathsf{coinID}$. |
| $\mathsf{sentCoins}$ | Authenticated descriptor of an append-only accumulator of outgoing coins, in sending order. It binds the contents and length $N$; for an MMR, it includes the leaf count and peaks. |
| $\mathsf{finalisedIndex}$ | Number of leading entries of $\mathsf{sentCoins}$ that have been finalised. Entries at zero-based indices $i<\mathsf{finalisedIndex}$ are finalised; the rest are pending. |

The client retains the data needed for $\mathsf{receivedCoins}$ non-inclusion and update proofs, and the outgoing coins and membership-proof data for $\mathsf{sentCoins}$. An outgoing leaf never changes after it is appended.

Every valid account state satisfies $0\le\mathsf{finalisedIndex}\le N$. $\mathsf{Ratchet}$ sets $\mathsf{finalisedIndex}$ to $N$; all other transitions preserve it.

#### ID

An account ID is:

$$
\mathsf{id}=\mathsf{H}_{\mathsf{id}}(\ell,P,\mathsf{salt}),
$$

where $\mathsf{H}_{\mathsf{id}}$ is the account-ID domain-separated hash. Here, $\ell$ is the ledger root at which the account is created, $P$ is its genesis publication key, and $\mathsf{salt}$ is a secret.

The ledger root binds the account to a point in ledger history. The genesis key fixes the account’s first nullifier. The salt prevents recovering the ID from the published key and the public ledger roots.

#### Address

An address is a hiding, binding commitment to an account ID. Multiple diversified addresses may commit to the same ID using different blinding randomness.

To receive a coin, the recipient proves that its address opens to the receiving account’s ID.

#### Coin

A coin contains:

* **$\mathsf{coinTag}$**: A 32-byte identifier chosen by the sender, unique among the coins it sends to one recipient. It need not be globally unique and may be negotiated by sender and recipient.
* **$\mathsf{value}$**: An integer amount in satoshis, bounded by $\mathsf{MAX\_MONEY}$. Zero is permitted.
* **$\mathsf{recipient}$**: The recipient’s address.
* **$\mathsf{coinID}$**: The identifier under which the recipient records the coin, derived from $\mathsf{coinTag}$ by the coin proof. This field is absent from the immutable outgoing leaf.
* **$\mathsf{anchor}$**: A ledger root under which the coin is proved finalised. This field is absent from the immutable outgoing leaf and supplied by the coin proof.

The immutable outgoing leaf consists of:

$$
(\mathsf{coinTag},\mathsf{value},\mathsf{recipient}).
$$

The coin proof derives $\mathsf{coinID}$ under a domain separator that names the kind of coin it proves:

$$
\mathsf{coinID}=
\begin{cases}
\mathsf{H}_{\mathsf{send}}(\mathsf{coinTag}) & \text{for a coin sent by an account,}\\
\mathsf{H}_{\mathsf{dep}}(\mathsf{coinTag}) & \text{for a deposit coin.}
\end{cases}
$$

The domains are disjoint, so a coin sent by an account never carries the ID of a deposit coin, whatever $\mathsf{coinTag}$ its sender chose. Without this, anyone who learns a pending deposit’s outpoint could send a coin with the deposit’s ID to its recipient and make the deposit unreceivable.

The coin proof supplies the publication root of a sigil that finalises the coin. This may be later than the publication that first finalised it. Outgoing entries never change or leave the account’s accumulator, so every later sigil of the same account finalises them too.

The receiver records the supplied anchor, but replay protection uses only $\mathsf{coinID}$. A later proof of the same coin ID under a different anchor does not make it receivable again.

#### Sigil

A sigil $\xi$ commits to an account state $\Sigma$ and contains:

* **$\mathsf{nullifier}$**: The publication key $\Sigma.\mathsf{pubkey}$.
* **$\mathsf{cm}$**: The hiding, binding commitment $\mathsf{cm}(\Sigma)$.
* **$\mathsf{anchor}$**: A recent ledger root satisfying the anchor-age rule ($A$, see [Parameters](#parameters)).
* **$\mathsf{sig}$**: A Schnorr signature by the $\mathsf{nullifier}$ key over the account commitment and sigil anchor.

The publication key was stored as $\mathsf{nullifier}$ in the previous finalised state. The first publication instead uses the genesis key bound by the account ID. A deposit sigil uses the deposit key bound by the deposit account’s ID and carries no signature.

The two anchors serve different purposes:

* The **sigil anchor** limits when consensus may accept a signed publication.
* The **account anchor** starts the interval covered by the sigil nullifier’s exclusion proof.

#### Signature

Sigils use BIP340 signatures:

$$
\mathsf{sig}=(R,s).
$$

Here, $R$ denotes the BIP340 nonce-point encoding. The signed message canonically encodes the account commitment and sigil anchor, with a protocol-specific domain separator.

Consensus verifies the signature of every published sigil other than the deposit sigil. The publication proof binds the account to the exact sigil accepted by consensus.

#### Sigil bundle

A sigil bundle contains sigils annotated with the address of the publisher that submitted them to the DA layer.

#### Deposit coin

A **deposit output** is an output paying $\mathsf{BRIDGE\_SCRIPT}$ in an L1 transaction that carries a well-formed $\mathsf{OP\_RETURN}$. Well-formed means exactly one $\mathsf{OP\_RETURN}$ output whose data is a single 32-byte push: an address committing to the recipient’s account ID. An output paying $\mathsf{BRIDGE\_SCRIPT}$ in a transaction without one is not a deposit output, and its funds cannot be credited.

Each deposit output at outpoint $(\mathsf{txid},\mathsf{vout})$, of $\mathsf{value}$ satoshis, becomes the **deposit coin** with leaf

$$
(\mathsf{coinTag},\mathsf{value},\mathsf{recipient})
=(\mathsf{H}(\mathsf{txid},\mathsf{vout}),\ \mathsf{value},\ \mathsf{address}),
$$

using a domain-separated hash, so that distinct outpoints give distinct tags. Its $\mathsf{coinID}$ is $\mathsf{H}_{\mathsf{dep}}(\mathsf{coinTag})$. The deposit coins of an L1 block are ordered by (transaction index, $\mathsf{vout}$).

#### Deposit account

For a DA block with at least one deposit output, confirming at Shielded CSV height $h$, let $\ell$ be the ledger root at height $h-1$. The block’s **deposit account state** $\Sigma_{\mathsf{dep}}$ is a function of $\ell$ and the block’s deposit outputs alone:

* $\mathsf{pubkey}:=\mathsf{nullifier}:=P_{\mathsf{dep}}(\ell)$, a nothing-up-my-sleeve point obtained by a standard hash-to-curve of $\ell$ under a protocol domain separator, so that no party can know its discrete logarithm. Nobody can therefore sign for the deposit account. The key is computed from $\ell$, by consensus and inside the coin proof alike; it is never a free witness. The account is never ratcheted, so its $\mathsf{nullifier}$ is unused.
* $\mathsf{id}:=\mathsf{H}_{\mathsf{id}}(\ell,P_{\mathsf{dep}}(\ell),\mathsf{salt}_{\mathsf{dep}})$, where $\mathsf{salt}_{\mathsf{dep}}$ is a protocol constant.
* $\mathsf{anchor}:=\mathsf{ledgerState}:=\ell$.
* $\mathsf{balance}:=0$ and $\mathsf{receivedCoins}$ the canonical empty root.
* $\mathsf{sentCoins}$ contains the block’s deposit coins in order, with $N$ their number, and $\mathsf{finalisedIndex}:=N$.

Its commitment $\mathsf{cm}(\Sigma_{\mathsf{dep}})$ uses a protocol-constant blinding, so every party computes the same value. The deposit account is public: its state hides nothing, and anyone can prove its coins. No account-validity proof exists for it, and none is needed: it is never the input of a transition, and the deposit coin proof establishes it through the deposit sigil instead.

#### Deposit sigil

Consensus finalises the deposit account by inserting the **deposit sigil**

$$
\xi_{\mathsf{dep}}=(P_{\mathsf{dep}}(\ell),\ \mathsf{cm}(\Sigma_{\mathsf{dep}}),\ \ell,\ \bot)
$$

as the first accepted sigil of block $h$. It carries no signature: consensus produces it from the L1 block instead of accepting it from a publisher, and every full node recomputes it. Its anchor is the root at height $h-1$, so it satisfies the anchor-age rule, and its nullifier is specific to $\ell$, so it never collides within the uniqueness window. Consensus accepts no other sigil with a deposit key as nullifier, and none can exist, since no signature can be produced for it.

#### Invoices and payment requests

Invoices are modeled after [Taproot Asset addresses](https://github.com/bitcoin/bips/pull/1489) as a [bech32m](https://github.com/bitcoin/bips/blob/master/bip-0350.mediawiki) string whose human-readable part names the network:
- `scsv` (mainnet)
- `tscsv` (test networks)
- `rscsv` (a local, in-memory ledger)

The data part is a [TLV](https://github.com/lightning/bolts/blob/master/01-messaging.md#type-length-value-format) stream, where each record is `type ‖ length ‖ value` with type and length in Lightning's [BigSize](https://github.com/lightning/bolts/blob/master/01-messaging.md#fundamental-types).

| Type | Field | Value |
|---|---|---|
| 0 | version | `u8`, required, `0` |
| 2 | address | 32 bytes, required: the payee's diversified address |
| 3 | courier | optional UTF-8 `http(s)` URL: where the payer delivers the coin proof |
| 5 | amount | optional `u64` big-endian; absent means the payer chooses |
| 7 | memo | optional UTF-8 |

Types appear in strictly increasing order, once each.

An unknown even type is refused and an unknown odd type skipped, so later versions can add optional fields.

Requests may contain up to 1023 characters. Exceeding 90 characters slightly reduces the checksum guarantees.

A payer refuses a request for another network and also accepts a bare 64-hex address as a request with no courier, amount or memo.

Without a courier the payer hands the coin proof over itself.

#### Integer bounds

* $\mathsf{MAX\_MONEY}$: The maximum amount in satoshis that an account's balance can contain.
* **Amounts**: Unsigned 64-bit integers, additionally constrained to $[0,\mathsf{MAX\_MONEY}]$.
* **Accumulator lengths and indices**: Unsigned 64-bit integers. Appends must not overflow the length.

Balance arithmetic is integer arithmetic without modular wraparound. Every output balance is range-checked. These bounds do not replace bridge issuance accounting.

### Ledger

The ledger is defined from its [blocks](#blocks) upward: the [accumulator](#ledger-accumulator) commits to their history, the [consensus rules](#consensus-rules) determine which sigils enter it, and the [parameters](#parameters) set the acceptance and retention windows. Read them in this order to understand the roots used by the relations.

#### Blocks

The ledger is an append-only sequence of Shielded CSV blocks. Each block contains the accepted sigils of one DA block, led by its deposit sigil if the block has deposit outputs, and enforces nullifier uniqueness over the $B$-block window defined below.

#### Ledger accumulator

Consensus maintains an MMR with one leaf per Shielded CSV block.

![Ledger accumulator](spec/ledger.png)

Each leaf is:

$$
\mathsf{hash}(
\mathsf{daBlockHeight}
\parallel
\mathsf{smtRoot}
\parallel
\mathsf{sigilRoot}
).
$$

* $\mathsf{daBlockHeight}$ is the height of the DA block carrying the accepted sigils.
* $\mathsf{smtRoot}$ commits to the set of nullifiers in the most recent $B$ Shielded CSV blocks.
* $\mathsf{sigilRoot}$ commits to the ordered list of accepted sigils in the current block, the deposit sigil first.

The Shielded CSV height is the leaf’s zero-based MMR index.

The MMR starts with a genesis leaf at height $0,$ containing no sigils:

$$
\mathsf{hash}(
0
\parallel
\mathsf{emptySmtRoot}
\parallel
\mathsf{emptySigilRoot}
).
$$

Accumulator encodings must bind their structure, lengths, and indices. Empty leaves, occupied leaves, and internal nodes must have unambiguous encodings.

<a id="ledger-notation-and-consensus-rules"></a>

#### Consensus rules

Let $h(\ell)$ denote the height of the newest MMR leaf in ledger root $\ell$.

The SMT at height $n$ contains nullifiers from blocks $(n-B,n].$

When validating a sigil in block $n$, consensus rejects its nullifier if it appears in a prior block in that interval or in an earlier accepted sigil in block $n$.

Within a DA block, candidate sigils are processed in a deterministic order. Only accepted sigils enter $\mathsf{sigilRoot}$ and the nullifier set.

Consensus accepts a sigil from a bundle only with a valid signature. The only unsigned sigil in any block is the deposit sigil, which consensus constructs from the L1 block itself and never takes from a bundle; a bundled sigil whose nullifier is a deposit key is rejected like any other unsigned one.

A ledger-history proof establishes that one root is a prefix of another. Prefix proofs may be reflexive: a root is a prefix of itself.

<a id="system-parameters"></a>

#### Parameters

A Shielded CSV block corresponds to a DA block containing at least one sigil accepted under the Shielded CSV consensus rules. A DA block with at least one deposit output always qualifies, since consensus inserts its deposit sigil. DA blocks containing no accepted sigil do not advance Shielded CSV height.

* $\mathsf{BRIDGE\_SCRIPT}$: The L1 output script that receives deposits. Consensus turns every deposit output paying it into a deposit coin, as described under deposit coins.
* **$A\ge1$ (`MAX_ANCHOR_AGE`)**: The maximum anchor age, in Shielded CSV blocks. A sigil published in block $n$, with anchor at height $a$, is admissible only if its anchor is a ledger prefix and:
  $$
  1\le n-a\le A.
  $$
* **$B\ge1$ (`UNIQUENESS_WINDOW`)**: The nullifier uniqueness window, in Shielded CSV blocks: a nullifier accepted in block $j$ is refused in blocks $(j, j+B)$ and admissible again from block $j+B$.
* **$A\le B$**: Lifetime uniqueness does not depend on $A$, but two other properties require $A\le B$, and both hold at $A=B$:
  * A sigil accepted in block $n$ with anchor height $a$ and included again in a later block $n'$, as after a DA reorganisation, is refused as spent while $n'-n<B$ and as stale once $n'-a>A$. Since $n-a\ge1$, every $n'>n$ is covered if and only if $A\le B$.
  * A sigil anchored at the root $t$ its exclusion evidence ends at is admissible while $n-t\le A$, and its publication composes with that evidence only while $n-t\le B$. With $A>B$ an admitted sigil could require fresher exclusion evidence before it can be ratcheted. The bound guarantees that the original evidence remains usable through the last admissible publication block; it does not assert that a later publication is permanently unratchetable.
* **$B'\ge B$ (retention)**: A node-local storage bound, not a consensus parameter. In the retained-block implementation, keeping exactly $B$ blocks suffices to maintain and restore the live uniqueness window. Larger retention permits rebuilding older window snapshots; it does not change sigil acceptance or ledger roots. Historical proof availability depends on retaining each snapshot's whole $B$-block window or storing snapshots separately, so $B'$ retained blocks do not imply $B'$ blocks of historical snapshot availability.

## Relations

Start with the [shared verification rules](#shared-verification-rules), which establish root authentication and state binding. The [subroutines](#subroutines) provide reusable checks for the [account transitions](#account-transitions). The final group describes [publication and coin proofs](#publication-and-coin-proofs), connecting ledger evidence to the coins recipients can credit.

The notation $h(\ell)$ and consensus rules used below are defined under [Consensus rules](#consensus-rules).

### Shared verification rules

[Root authentication](#root-authentication) explains why a proof of history extension needs an authenticated endpoint. [Account-proof binding](#account-proof-binding) then defines what every recursive account proof must certify. Both rules apply to all the relations below.

#### Root authentication

A history proof establishes extension, not consensus validity. Clients authenticate an adopted ledger root using the validator’s signature, and authenticate earlier roots through history proofs linking them to that adopted root.

Account proofs bind their $\mathsf{ledgerState}$ to their proof statement. Clients must not treat an account proof as anchored to an authenticated ledger unless that bound root is authenticated. Proving it a prefix of an authenticated root suffices.

Coin proofs bind the supplied coin anchor to the proven finalisation. The $\mathsf{Receive}$ relation establishes that this anchor lies in the receiving account’s updated ledger history.

#### Account-proof binding

Each account-validity proof binds the complete account state through a hiding, binding state commitment:

$$
C_\sigma=\mathsf{cm}(\sigma).
$$

It also binds any exposed account fields, including its ledger root, to that same state.

Every non-genesis transition:

1. recursively verifies a predecessor account-validity proof;
2. checks that its private input account state opens the commitment certified by that proof;
3. enforces the transition’s constraints; and
4. produces a proof attesting to the validity of the complete output state.

$\mathsf{Genesis}$ is the only account-validity base case. The deposit account has no account-validity proof; a deposit coin is proved through the deposit sigil by the coin proof’s deposit case.

$\mathsf{Receive}$ additionally verifies a coin proof bound to the exact incoming coin.

The predecessor proofs and commitment-opening witnesses are implicit in the relation inputs below. A coin-proof wrapper may keep account-proof statements and witnesses private while exposing the coin and its anchor.

### Subroutines

[updateLedgerState](#1-updateledgerstate) advances the account’s ledger view, and [verifySigil](#2-verifysigil) checks a finalisation. These helpers are called within relations and do not produce independent proofs.

#### 1. updateLedgerState

After $\mathsf{Genesis}$, this is the only subroutine that changes an account’s ledger root. Its callers specify which other fields change or remain equal.

$$
\mathsf{updateLedgerState}(\sigma,\sigma',\ell,\pi_{\mathsf{hist}})
$$

**Arguments**

| Field | Meaning |
| --- | --- |
| $\sigma$, $\sigma\prime$ | Input and output account states. |
| $\ell$ | Target ledger root. |
| $\pi_{\mathsf{hist}}$ | Proof that the input ledger root is a prefix of the target. |

**Checks**

1. Verify that $\sigma.\mathsf{ledgerState}$ is a prefix of $\ell$.
2. Set $\sigma'.\mathsf{ledgerState}:=\ell$.

#### 2. verifySigil

Checks that $\xi$ is the first publication of the account’s publication key at or after its account anchor and commits to the exact state $\Sigma$.

$$
\mathsf{verifySigil}
(\Sigma,\xi,\Pi_{\mathsf{pub}},\Pi_{\mathsf{excl}},\ell_{\mathsf{pub}})
$$

**Arguments**

| Field | Meaning |
| --- | --- |
| $\Sigma$, $\xi$ | Committed account state, its commitment opening, and the sigil. |
| $\Pi_{\mathsf{pub}}$, $\Pi_{\mathsf{excl}}$ | Publication and exclusion proofs. |
| $\ell_{\mathsf{pub}}$ | Publication ledger root. |

**Checks**

1. $\xi.\mathsf{nullifier}=\Sigma.\mathsf{pubkey}$.
2. $\xi.\mathsf{cm}=\mathsf{cm}(\Sigma)$, using the private commitment opening.
3. $\Pi_{\mathsf{pub}}$ proves inclusion of the exact sigil in the $\mathsf{sigilRoot}$ at height $n$, where $n=h(\ell_{\mathsf{pub}}).$
4. $\Pi_{\mathsf{excl}}$ proves that $\Sigma.\mathsf{pubkey}$ is absent from SMT snapshots at heights $h_1<\dots<h_m, m\ge1.$ The snapshots cover the interval from the account anchor through $t$, inclusive:
   $$
   \begin{align*}
   h(\Sigma.\mathsf{anchor})\le h_1 &<h(\Sigma.\mathsf{anchor})+B,\\
   h_{j+1}-h_j &\le B,\\
   h_m &= t.
   \end{align*}
   $$
   Each snapshot is authenticated under a ledger root of which $\ell_{\mathsf{pub}}$ is an extension, shown by a consistency proof; a snapshot authenticated under $\ell_{\mathsf{pub}}$ itself needs no consistency proof.
5. The publication block follows the exclusion endpoint by at most $B$ blocks: $1\le n-t\le B.$ In other words, the client’s exclusion interval and consensus’s uniqueness window together cover all possible earlier publications from the account anchor through publication.

### Account transitions

[Genesis](#1-genesis) creates the initial state. An account can then [update its ledger view](#2-update-ledger-state), [send coins](#3-send-outgoing-coin), [ratchet after publication](#4-ratchet), or [receive coins](#5-receive-incoming-coin). Each entry presents its public statement, private witness and constraints in that order.

Each transition exposes the commitment to its complete output state and that state’s ledger root. Other account fields remain private unless explicitly exposed. Public fields of a recursively verified predecessor proof are private witnesses to the enclosing proof unless its own statement exposes them.

Genesis is the base case; every other transition verifies a predecessor account-validity proof. Predecessor proofs and commitment-opening witnesses are implicit in the private inputs below.

<a id="genesis"></a>

#### 1. Genesis

$\mathsf{Genesis}$ requires no on-chain publication. The account may receive coins before its first finalisation.

**Public statement**

| Field | Meaning |
| --- | --- |
| $C_\sigma=\mathsf{cm}(\sigma)$ | Commitment to the complete genesis state. |
| $\sigma.\mathsf{ledgerState}$ | Ledger root bound to that state; equals $\ell$. |

**Private witness**

| Field | Meaning |
| --- | --- |
| $\ell$, $P$, $\mathsf{salt}$ | Genesis ledger root, publication key and secret salt. |
| Next nullifier key | Fresh ephemeral public key. |
| $\sigma$ | Complete output state and its commitment opening. |

**Constraints**

1. Set $\sigma.\mathsf{id}:=\mathsf{H}_{\mathsf{id}}(\ell,P,\mathsf{salt})$.
2. Set $\sigma.\mathsf{ledgerState}:=\ell$.
3. Set $\sigma.\mathsf{anchor}:=\ell$.
4. Set $\sigma.\mathsf{balance}:=0$.
5. Set $\sigma.\mathsf{pubkey}:=P$.
6. Set $\sigma.\mathsf{nullifier}$ to the supplied next key.
7. Set $\mathsf{receivedCoins}$ to its canonical empty root.
8. Set $\mathsf{sentCoins}$ to its canonical empty descriptor, with $N=0$.
9. Set $\sigma.\mathsf{finalisedIndex}:=0$.

No transition changes $\mathsf{id}$. Only $\mathsf{Ratchet}$ changes $\mathsf{pubkey}$ or $\mathsf{anchor}$. Hence the ID fixes both the account’s first publication key and the start of its first exclusion interval.

> **Soundness note.** Two genesis states with the same ID carry the same publication key $P$ and account anchor $\ell$. The first publication of $P$ at or after $\ell$ excludes every later one, via $\mathsf{verifySigil}$. At most one of them is therefore finalised. A coin credited to both is therefore spent at most once.
$P$ may have been published before $\ell$. Every sigil committing to this account binds $\mathsf{id}$ through $\mathsf{cm}(\Sigma)$ and hence $\ell$, so it is published after $\ell$. A publication under another ID commits to a different state and cannot be applied here.

<a id="update-ledger-state"></a>

#### 2. Update ledger state

**Public statement**

| Field | Meaning |
| --- | --- |
| $C_{\sigma\prime}=\mathsf{cm}(\sigma\prime)$ | Commitment to the complete output state. |
| $\sigma\prime.\mathsf{ledgerState}$ | Updated ledger root; equals $\ell$. |

**Private witness**

| Field | Meaning |
| --- | --- |
| $\sigma$ | Input state and its commitment opening. |
| Predecessor proof | Account-validity proof certifying the input state. |
| $\ell$, $\pi_{\mathsf{hist}}$ | Target ledger root and history proof. |
| $\sigma\prime$ | Complete output state and its commitment opening. |

**Constraints**

1. Execute $\mathsf{updateLedgerState}$.
2. Preserve all other account fields.

<a id="send-outgoing-coin"></a>

#### 3. Send outgoing coin

**Public statement**

| Field | Meaning |
| --- | --- |
| $C_{\sigma\prime}=\mathsf{cm}(\sigma\prime)$ | Commitment to the complete output state. |
| $\sigma\prime.\mathsf{ledgerState}$ | Ledger root preserved from the input state. |

**Private witness**

| Field | Meaning |
| --- | --- |
| $\sigma$ | Input state and its commitment opening. |
| Predecessor proof | Account-validity proof certifying the input state. |
| $c$ | Outgoing coin, with no anchor. |
| Append witness | Accumulator append evidence, if required. |
| $\sigma\prime$ | Complete output state and its commitment opening. |

**Constraints**

1. Constrain $0\le c.\mathsf{value}\le\mathsf{MAX\_MONEY}$.
2. Check $\sigma.\mathsf{balance}\ge c.\mathsf{value}$.
3. Check that $\mathsf{c.anchor}$ is unset.
4. Set $\sigma'.\mathsf{balance} =\sigma.\mathsf{balance}-c.\mathsf{value}.$
5. Prove that the outgoing coin is appended at index $N$ to $\mathsf{sentCoins}$, preserving every existing leaf.
6. Set the new authenticated length to $N+1$, without overflow.
7. Preserve all other account fields, including $\mathsf{finalisedIndex}$.

The wallet must avoid reusing a coin tag for the same recipient. The recipient cannot consume both coins.

<a id="ratchet"></a>
<a id="3-applysigil"></a>

#### 4. Ratchet

$\mathsf{Ratchet}$ applies a successful publication.

**Public statement**

| Field | Meaning |
| --- | --- |
| $C_{\sigma\prime}=\mathsf{cm}(\sigma\prime)$ | Commitment to the complete output state. |
| $\sigma\prime.\mathsf{ledgerState}$ | Publication ledger root $\ell_{\mathsf{pub}}$. |

**Private witness**

| Field | Meaning |
| --- | --- |
| $\Sigma$, $\sigma\prime$ | Committed input state, output state and commitment openings. |
| $\xi$ | Sigil committing to the input state. |
| $\Pi_{\mathsf{pub}}$, $\Pi_{\mathsf{excl}}$ | Publication and exclusion proofs. |
| $\ell_{\mathsf{pub}}$ | Publication ledger root. |
| $\pi_{\mathsf{hist}}$ | History proof from $\Sigma.\mathsf{ledgerState}$ to $\ell_{\mathsf{pub}}$. |

**Constraints**

1. Execute $\mathsf{verifySigil}$.
2. Execute $\mathsf{updateLedgerState} (\Sigma,\sigma',\ell_{\mathsf{pub}},\pi_{\mathsf{hist}}).$
3. Set $\sigma'.\mathsf{anchor}:=\ell_{\mathsf{pub}}$.
4. Set $\sigma'.\mathsf{pubkey}:=\Sigma.\mathsf{nullifier}$.
5. Set $\sigma'.\mathsf{nullifier}$ to a newly generated ephemeral public key.
6. Set $\sigma'.\mathsf{finalisedIndex}:=\Sigma.\mathsf{sentCoins}.N$.
7. Preserve $\mathsf{id}$, $\mathsf{balance}$, $\mathsf{receivedCoins}$, and the complete $\mathsf{sentCoins}$ descriptor.

The input must be the exact state committed by the published sigil. Changes to a candidate state require a different commitment; they cannot be applied under an existing signature.

<a id="receive-incoming-coin"></a>

#### 5. Receive incoming coin

**Public statement**

| Field | Meaning |
| --- | --- |
| $C_{\sigma\prime}=\mathsf{cm}(\sigma\prime)$ | Commitment to the complete output state. |
| $\sigma\prime.\mathsf{ledgerState}$ | Ledger root after merging the account and coin histories. |

**Private witness**

| Field | Meaning |
| --- | --- |
| $\sigma$ | Input state and its commitment opening. |
| Predecessor proof | Account-validity proof certifying the input state. |
| $c$, $\pi_c$ | Incoming coin and its coin proof. |
| Address opening | Opening of the recipient address to $\sigma.\mathsf{id}$. |
| $\pi_{\mathsf{hist}}$ | Ledger-history proof, when needed. |
| $\pi_{\mathsf{abs}}$ | Non-inclusion proof for $c.\mathsf{coinID}$. |
| $\sigma\prime$ | Complete output state and its commitment opening. |

**Constraints**

1. Recursively verify $\pi_c$, bound to the exact coin and supplied anchor.
2. Verify that $\mathsf{c.recipient}$ opens to $\sigma.\mathsf{id}$.
3. Verify that $\mathsf{c.coinID}$ is absent from $\sigma.\mathsf{receivedCoins}$.
4. Merge the ledger views:
   * If the account ledger root is a proper prefix of the coin anchor, invoke $\mathsf{updateLedgerState}$ with the coin anchor as target.
   * If the coin anchor is a proper prefix of the account ledger root, verify that history proof and preserve $\mathsf{ledgerState}$.
   * If the roots are equal, preserve $\mathsf{ledgerState}$.
5. Insert $c$ at key $\mathsf{c.coinID}$ by recomputing the authenticated-map root using the same path that established non-inclusion.
6. Constrain $0\le c.\mathsf{value}\le\mathsf{MAX\_MONEY}$.
7. Set:
   $$
   \sigma'.\mathsf{balance}
   =\sigma.\mathsf{balance}+c.\mathsf{value},
   $$
   without wraparound and with the result at most $\mathsf{MAX\_MONEY}$.
8. Preserve all other account fields.

The history check always places the coin anchor in the history of the output account’s ledger root. Only the first case changes that root.

### Publication and coin proofs

[Publication proofs](#1-publication-proofs) establish where a sigil appears, while [exclusion proofs](#2-exclusion-proofs) establish where its key does not appear. Read these together before [coin proofs](#3-coin-proofs), which connect a finalised account state or deposit sigil to a particular coin.

<a id="publication-proofs"></a>

#### 1. Publication proofs

**Public statement**

| Field | Meaning |
| --- | --- |
| $\xi$ | Exact published sigil. |
| $\ell_{\mathsf{pub}}$ | Root whose newest block contains the sigil. |

**Proof data**

| Field | Meaning |
| --- | --- |
| Sigil membership path | Opens the sigil under the block’s $\mathsf{sigilRoot}$. |
| Block leaf and MMR path | Open the newest block under the publication root. |

A publication proof authenticates:

1. the exact sigil as a leaf of a block’s $\mathsf{sigilRoot}$; and
2. that block’s MMR leaf as the newest leaf under $\ell_{\mathsf{pub}}$.

A lookup intended to finalise an account specifies both its publication key and its account anchor. The service returns the first publication at or after that anchor.

Service behaviour is not trusted: the client verifies publication and exclusion proofs. Returning a later publication cannot bypass $\mathsf{verifySigil}$.

<a id="exclusion-proofs"></a>

#### 2. Exclusion proofs

**Public statement**

| Field | Meaning |
| --- | --- |
| Publication key and interval | Key whose absence is claimed and the requested interval. |
| $\ell_t$ | Exclusion endpoint root authenticating the snapshot evidence. The publication root must later extend it. |

**Proof data**

| Field | Meaning |
| --- | --- |
| SMT non-membership paths | Prove the key absent from selected snapshots. |
| Snapshot and history evidence | Authenticate snapshot heights and windows in the publication history. |

For a publication key and requested interval, the vRPC selects authenticated SMT snapshots whose windows cover that interval and proves non-membership in each snapshot.

The client checks snapshot heights, coverage, and authentication under a ledger root that the publication ledger root extends.

<a id="coin-proofs"></a>

#### 3. Coin proofs

Both cases below expose the same public statement. The [account-coin case](#finalised-account-coin-proof) opens a coin below the sender’s finalised index; the [deposit case](#deposit-coin-proof) reconstructs the public deposit state and proves its sigil was published. Read the shared statement first, then the witness and constraints for the relevant case.

**Public statement (both cases)**

| Field | Meaning |
| --- | --- |
| $\mathsf{coinID}$, $\mathsf{value}$, $\mathsf{recipient}$ | Coin identifier, value and recipient. |
| $\mathsf{anchor}$ | Supplied anchor under which the coin is finalised. |

A coin proof is a wrapper. Every other input is private, and the recipient learns neither which case was proved nor any inner witness. $\mathsf{Receive}$ verifies the wrapper under a single verification key. The wrapper proves one of the two cases below; each derives $\mathsf{coinID}$ from the opened leaf’s $\mathsf{coinTag}$ under its own domain separator, so the two cases can never expose the same $\mathsf{coinID}$.

> <a id="finalised-account-coin-proof"></a>
>
> **Case 3a: Finalised account coin**
>
> **Private witness**
>
> | Field | Meaning |
> | --- | --- |
> | Account-validity proof and commitment opening | Certify the complete sender state $\sigma$. |
> | $\mathsf{sentCoins}$ descriptor, membership path, $i$ | Private accumulator descriptor, leaf opening and index. |
>
> **Constraints**
>
> 1. Verify the account-validity proof of a sender account state $\sigma$, bound to its complete state commitment.
> 2. Verify membership of the immutable outgoing leaf $(\mathsf{coinTag},\mathsf{value},\mathsf{recipient})$ at zero-based index $i$ under $\sigma.\mathsf{sentCoins}$.
> 3. Set $\mathsf{coinID}:=\mathsf{H}_{\mathsf{send}}(\mathsf{coinTag})$.
> 4. Check the accumulator’s authenticated length $N$: $N$ is obtained from the private accumulator descriptor or membership witness and checked against the authenticated accumulator commitment, and need not be an additional public input.
> 5. Constrain
>    $$
>    0\le i<\sigma.\mathsf{finalisedIndex}\le N.
>    $$
> 6. Check that the supplied anchor equals $\sigma.\mathsf{anchor}$.
>
> Since only $\mathsf{Ratchet}$ advances $\mathsf{finalisedIndex}$, every coin accepted in this case belongs to a prefix committed by a successfully finalised account state.
>
> ---
>
> <a id="deposit-coin-proof"></a>
>
> **Case 3b: Deposit coin**
>
> **Private witness**
>
> | Field | Meaning |
> | --- | --- |
> | $\ell$ | Ledger root preceding the deposit block. |
> | Deposit outputs and index $i$ | Outputs of one DA block in consensus order and coin index. |
> | $\ell_{\mathsf{pub}}$, $\Pi_{\mathsf{pub}}$ | Publication root and proof. |
>
> **Constraints**
>
> 1. Compute $P_{\mathsf{dep}}(\ell)$ and $\Sigma_{\mathsf{dep}}$ from $\ell$ and the deposit outputs, as given under the deposit account.
> 2. Verify that $\Pi_{\mathsf{pub}}$ places the sigil $(P_{\mathsf{dep}}(\ell),\mathsf{cm}(\Sigma_{\mathsf{dep}}),\ell,\bot)$ in the $\mathsf{sigilRoot}$ at height $h(\ell_{\mathsf{pub}})$.
> 3. Check that $(\mathsf{coinTag},\mathsf{value},\mathsf{recipient})$ is the leaf of the $i$-th deposit coin, with $0\le i<N$.
> 4. Set $\mathsf{coinID}:=\mathsf{H}_{\mathsf{dep}}(\mathsf{coinTag})$.
> 5. Constrain $0\le\mathsf{value}\le\mathsf{MAX\_MONEY}$.
> 6. Check that the supplied anchor equals $\ell_{\mathsf{pub}}$.
>
> No account-validity proof and no exclusion proof are involved. The sigil’s nullifier is a point nobody can sign for, so the only way it enters a $\mathsf{sigilRoot}$ is consensus inserting it from the L1 block; and consensus inserts one deposit sigil per block under a key specific to that block’s $\ell$, so the question $\mathsf{verifySigil}$’s exclusion proof answers, whether an earlier publication of the same key exists, does not arise.
>
> **Soundness note.** A list of deposit outputs other than the one consensus extracted from L1 yields a different $\mathsf{cm}(\Sigma_{\mathsf{dep}})$, hence a sigil in no $\mathsf{sigilRoot}$, since the commitment is binding and the blinding is fixed. The proof therefore shows that the coin is one of the deposits consensus recorded for that block, and nothing more: whether consensus extracted L1 faithfully is the audit described under the deposit flow. A deposit coin’s ID is unique to its outpoint and lies in a domain no sent coin can reach, so the recipient’s $\mathsf{receivedCoins}$ credits it at most once and nobody can pre-empt it.

## Operation

[Architecture](#architecture) assigns the protocol’s responsibilities to nodes and trusted parties. The [wallet rules](#wallet) describe client behaviour outside the circuits, and [security considerations](#security-considerations) collect the resulting trust and privacy assumptions.

### Architecture

The [consensus layers](#consensus-layers) divide responsibility between Shielded CSV, Bitcoin, the bridge and the DA layer. The following sections distinguish [nodes](#nodes), whose responses clients verify, from [trusted parties](#trusted-parties), whose keys and behaviour the protocol relies on.

#### Consensus layers

| Component             | Responsibility                                                                             |
| --------------------- | ------------------------------------------------------------------------------------------ |
| Shielded CSV consensus | Validate sigils, enforce the recent uniqueness window, insert deposit sigils, and maintain the ledger accumulator |
| Multisig bridge       | Hold BTC deposited to $\mathsf{BRIDGE\_SCRIPT}$ and handle withdrawals                     |
| L1 Bitcoin            | Hold the native BTC backing asset and carry deposit transactions                           |
| DA layer              | Carry published sigil bundles; L1 Bitcoin is also the DA layer, and the initial demo uses Mutinynet |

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
* deterministic processing of candidate sigils;
* nullifier uniqueness within the $B$-block window; and
* deposit extraction, recomputing each block’s deposit sigil directly from the L1 block.

It maintains the ledger accumulator and recent validation state. Historical proof-serving data may be pruned.

<a id="verifiable-rpc-vrpc"></a>

**Verifiable RPC (vRPC)**

A vRPC retains a range of historical sigils and corresponding accumulator data, and serves publication and exclusion proofs.

Its responses are verified by clients. No correctness assumption is placed on the service.

<a id="archival-node"></a>

**Archival node**

An archival node retains historical sigils and the data required to serve older publication and exclusion proofs.

<a id="parties"></a>

#### Trusted parties

The [validator](#validator) enforces consensus and signs ledger roots that light clients trust. The [publisher](#publisher) collects sigils and posts signed bundles. Read their responsibilities alongside the [security considerations](#security-considerations) to distinguish trust in ledger validity from reliance on publication.

<a id="validator"></a>

**Validator**

The validator enforces the consensus rules and signs ledger MMR roots.

Light clients relying on these signatures trust the validator to enforce the rules, construct the accumulator correctly, and not equivocate. These are safety assumptions in addition to the liveness assumption of non-censorship.

The signed roots also commit to deposit sigils. Full nodes recompute each deposit sigil from L1, so a validator that invents or omits a deposit is detected in the same way as one that accepts an invalid sigil. Light clients take deposit sigils from the signed root, which is the existing safety assumption.

<a id="publisher"></a>

**Publisher**

The publisher collects sigils into bundles, signs the bundles, and submits them to the DA layer.

In the initial iteration, the publisher and validator are the same party. Publisher signatures may provide preconfirmations, but do not replace the publication and exclusion evidence required by the account relations.

### Wallet

[Genesis key generation](#genesis-key-generation) covers the account’s initial key and salt. [Deposits](#deposits) covers address privacy, discovery and recovery. [Signing and retries](#signing-and-retries) explains when the wallet may retransmit or replace a candidate sigil. These are client responsibilities in addition to the proof constraints.

The wallet is the client-side implementation of the account relations. It holds the plaintext account state and keys, and follows these rules, which are not enforced by any circuit.

#### Genesis key generation

The client generates $P$ and $\mathsf{salt}$ outside the circuit. It should derive $P$ from its seed and $\ell$, so that no two of its accounts share a genesis key.

#### Deposits

A deposit is credited by whoever owns the address in its $\mathsf{OP\_RETURN}$, so a wallet is involved on the receiving side even when the depositor is a plain L1 wallet. A deposit output with a malformed $\mathsf{OP\_RETURN}$, or naming an address nobody owns, is unrecoverable. A wallet that is itself the depositor constructs the deposit transaction rather than handing the user a bridge address to pay.

A deposit is public on L1, as in any transparent-to-shielded transfer. The receiving wallet therefore hands out a fresh diversified address for every expected deposit and never reuses it in an ordinary invoice. It discovers deposits by watching L1 for $\mathsf{BRIDGE\_SCRIPT}$ outputs naming its addresses, scans for them on recovery from seed, and builds the deposit coin proof itself.

#### Signing and retries

A publication key must have at most one live sigil. Retransmitting an identical signed sigil is permitted; signing a changed commitment or anchor under the same key is not, while the earlier sigil may still be accepted.

Before replacing a submitted candidate, the client establishes that:

* the old sigil anchor is no longer admissible for the next publication block; and
* the account’s publication key has not appeared from the account anchor through the current authenticated tip.

The client then discards the old candidate and signs the current state.

An unsuccessful publication does not itself execute an account transition. A successfully published candidate must be applied to its exact committed state.

Historical exclusion, rather than the signing policy, prevents a later publication under the same key from being accepted as another valid finalisation.

### Security considerations

Clients verify proof-serving responses themselves. Light clients still trust the validator to enforce consensus, construct the accumulator correctly and avoid equivocation; a history proof establishes extension rather than consensus validity (see [Root authentication](#root-authentication)).

A coin proof exposes the coin and its anchor while keeping the account proof and other witnesses private. Deposits are public on L1, so receiving wallets use fresh diversified addresses (see [Deposits](#deposits)).

## Future work

* Fork recovery and account migration between ledger histories.
* Removing the trusted validator by replacing root-signature trust with chain-state proofs.
* Post-quantum nullifier schemes and analysis of their security properties.
* BTC-collateralised flatcoins and a BitVM Argo bridge.
* Formal verification, including Lean.
* Atomic swaps, payment channels, and timelocks.
* Pre-confirmations via Bitcoin staking
* Reduce onchain footprint of sigils: 
	- Add half aggregation
	- Add compact anchors
* Multisig via FROST
