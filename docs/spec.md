# Shielded CSV protocol specification

*Authored by: https://ideal.group/*
*Last revised: 22 Nov 2026*

Shielded CSV is a private payments protocol designed for high throughput and low latency. Accounts keep their state and validity proofs off-chain and exchange coins directly. Each account finalises its state by publishing a short commitment on-chain, preventing it from finalising conflicting histories.

BTC enters through L1 deposits, which consensus finalises as outgoing coins of a public deposit account. BTC leaves through withdrawals: coins addressed to commitments to L1 output scripts. The bridge holds the deposited BTC and pays those scripts once the coins are finalised.

This document specifies a minimum viable Shielded CSV metaprotocol on Bitcoin. It treats cryptographic primitives, including zk-SNARKs, as black boxes.

Read the [Overview](#overview) for the concepts and payment flows, then the [Specification](#specification) for the data structures and ledger rules. The [Relations](#relations) define the proof constraints; both Specification and Relations are normative. [Operation](#operation) explains how nodes and wallets use them, including trust assumptions, and [Future work](#future-work) lists unresolved extensions.

## Overview

Begin with [accounts and coins](#accounts-and-coins) to understand private state and value transfers, then [sigils and finalisation](#sigils-and-finalisation) to see how that state is committed on-chain. The [payment](#payment-flow) and [deposit](#deposit-flow) flows put these concepts together. Use the [notation guide](#notation-guide) as a reference for the formal sections.

### Accounts and coins

An account’s state is private to its owner. It holds a balance, the coins received, the coins sent, and a proof that every transition producing it was valid. Transitions happen off-chain. $\mathsf{Send}$ debits the balance and appends an outgoing **coin**, a value addressed to a recipient. $\mathsf{Receive}$ credits a coin once a **coin proof** shows that it lies in a sender state that has been finalised. The proof travels with the state and is extended at each transition, so a recipient verifies one proof rather than the sender’s history.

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
| Deposits | Defined in this version | Future work |

In either mode, senders submit to the [publisher](#publisher). Under L1 sequencing, the validator signs roots every full node can derive from L1; it does not order sigils. Under validator sequencing, the publisher runs with the validator and passes sigils to it.

An L2 block’s **ordinal** is its zero-based position in the ledger’s history MMR: genesis has ordinal 0, followed by L2 blocks 1, 2, and so on. This is the block’s **Shielded CSV height**, used to count the $A$- and $B$-block windows.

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

Suppose Alice pays Bob. Alice creates a coin addressed to Bob and debits her private balance. She prepares a sigil committing to that state and gives Bob the coin’s handoff. Once the sigil is published, Bob completes the coin proof and credits his balance; Alice ratchets her own account separately.

> **Send** (create coin) → **Prepare** (commit to state) → **Publish** (finalise coin) → **Receive** (verify proof and credit balance)

1. The sender creates outgoing coins using $\mathsf{Send}$.
2. The sender obtains exclusion evidence for its sigil, signs it to commit to its state, and constructs the prepared-sigil proof $\pi_{\mathsf{prep}}$.
3. The sender submits the sigil and obtains a receipt (see [Preconfirmations](#preconfirmations)).
4. The sender gives each recipient its coin, membership evidence, $\pi_{\mathsf{prep}}$ and the receipt, encrypted to the recipient’s mailbox key (see [Courier messages](#courier-messages)).
5. The recipient verifies the handoff and receipt, checking that the coin is addressed to it and that the sigil’s anchor is a ledger root of its own network (see the wallet’s [confirmation checks](#confirmations-1)). The incoming payment is now preconfirmed.
6. Once the sigil is published, anyone with the handoff data can complete the coin proof using its publication proof.
7. The recipient verifies the coin proof and credits the coin using $\mathsf{Receive}$.
8. The sender applies $\mathsf{Ratchet}$ before publishing its next sigil.

The sender may go offline after step 4. Anyone with the handoff data can construct the same coin proof; it does not depend on the sender’s $\mathsf{Ratchet}$, which advances only the sender’s account.

> **Note — Publisher fees.** Publisher fees will use this property. A fee is an outgoing coin to the publisher in the committed state. The publisher completes its coin proof using $\pi_{\mathsf{prep}}$ and the sigil’s publication proof. Fees are not otherwise specified in this version.

If $\xi$ is never published, its coins are never finalised. The sender replaces it (see [Signing and retries](#signing-and-retries)) and hands each recipient the new $\pi_{\mathsf{prep}}$.

### Confirmations

A payment passes through three kinds of confirmation, each a statement about the sigil that finalises it:

1. **Preconfirmation.** The admitting party has promised that consensus will accept the sigil (see [Preconfirmations](#preconfirmations)).
2. **L2 confirmation.** A publication proof places the sigil under a ledger root the validator has signed, or under a prefix of one. Under validator sequencing, this precedes the first L1 confirmation; under L1 sequencing, this follows it, because the validator signs only after the carrying L1 block exists.
3. **L1 confirmations.** The sigil has $k$ L1 confirmations when the DA transaction carrying it has $k$ confirmations on Bitcoin.

Light clients treat L2 confirmation as final under the [validator trust assumptions](#validator). Receiving a coin does not require the sender to ratchet its account.

#### Preconfirmations

A sigil is **preconfirmed** when the **admitting party** returns a signed [receipt](#receipt) promising that consensus will accept it. This party is the publisher under L1 sequencing and the validator under validator sequencing. Wallets pin its **receipt key**.

1. The sender signs its sigil, records it as its account’s single live sigil, and submits it to the publisher. Under validator sequencing, the publisher forwards it to the validator.
2. The admitting party checks that consensus would accept the sigil in the next L2 block, admitting at most one live sigil per nullifier. An unpublished sigil stops being live once its anchor is inadmissible for the next block, and the sender may then replace it under the same key (see [Signing and retries](#signing-and-retries)). It durably records the sigil and signs a receipt, which the publisher returns to the sender.
3. The sender verifies the receipt against its live sigil and pinned receipt key, then stores it. The payment is now preconfirmed. Recipients receive the same assurance through the [payment handoff](#payment-flow).
4. The sigil is posted to the DA layer in a bundle or L2 block. If publication is lost, the responsible [publisher](#publisher) or [validator](#validator) resubmits the same bytes.

A receipt does not establish publication. The account makes no further transition until the sigil is published and ratcheted on.

### Deposit flow

BTC enters Shielded CSV through an L1 transaction paying $\mathsf{BRIDGE\_SCRIPT}$. Since L1 Bitcoin is also the DA layer, consensus sees the deposit in the block that confirms it. For every such block it builds a deposit account whose outgoing coins are the block’s deposits, and inserts a deposit sigil finalising it (see [Data structures](#data-structures)).

1. The recipient hands the depositor a 32-byte deposit address, one its wallet issued for this deposit (see [Deposits](#deposits)).
2. The depositor broadcasts a transaction with an output paying $\mathsf{BRIDGE\_SCRIPT}$ and an $\mathsf{OP\_RETURN}$ output carrying that address.
3. The transaction confirms in L1 block $n$, whose deposits enter the ledger in the L2 block at height $h$. From the ledger root $\ell$ at height $h-1$ and the block’s deposit outputs, consensus builds the deposit account state $\Sigma_{\mathsf{dep}}$. It places the deposit sigil first in the leaf for $h$, and the validator signs a root covering that leaf.
4. Someone rebuilds $\Sigma_{\mathsf{dep}}$ from $\ell$ and the block’s deposit outputs. It obtains the deposit sigil’s publication proof from any full node or vRPC and constructs the deposit coin proof.
5. The recipient verifies the coin proof and credits the coin using $\mathsf{Receive}$.

Anyone can construct the deposit coin proof from public data; the recipient needs its outpoint and address opening to recover and credit it. Full nodes recompute each deposit sigil from L1, detecting fabricated, inflated or omitted deposits. Anyone can also check that total credited deposits do not exceed payments to $\mathsf{BRIDGE\_SCRIPT}$.

### Withdrawal flow

A withdrawal is an ordinary payment whose recipient is a **withdrawal commitment** $w$ (see [Data structures](#data-structures)) to an L1 output script $s$ under a salt $r$. The bridge pays $s$ once the coin is finalised. Consensus and the account relations are unchanged.

1. The sender constructs the outgoing coin $(\mathsf{coinID},w,v)$ with $\mathsf{Send}$. The transition binds $w$ into the coin identifier and outgoing leaf. The bridge checks its opening separately. It proceeds as in [Payment flow](#payment-flow) steps 1 to 3, obtaining $\pi_{\mathsf{prep}}$ and a receipt.
2. The sender hands the bridge the **claim**: the contents of the handoff of [Payment flow](#payment-flow) step 4, unencrypted, plus the opening $(s,r)$. It may then go offline.
3. The bridge checks the claim as a recipient checks a handoff. It also checks that $w$ opens to $(s,r)$, that $(s,v)$ meets its conditions (see [Bridge](#bridge)), and that the coin’s withdrawal key is not in its paid set. It returns a signed acknowledgement, which promises payment only on finalisation.
4. Once the sigil has $D$ L1 confirmations, the bridge completes the coin proof from $\pi_{\mathsf{prep}}$ and its own publication proof, as a recipient would ([Payment flow](#payment-flow), step 6). It verifies the proof.
5. The bridge records the withdrawal key as paid. It then pays $v$, less its fee, to $s$ from $\mathsf{BRIDGE\_SCRIPT}$, with an $\mathsf{OP\_RETURN}$ output carrying the key. The sender recognises the payout by the key.

If the sigil is never published, the sender may replace it and give the bridge the new $\pi_{\mathsf{prep}}$ (see [Signing and retries](#signing-and-retries)). If it drops the coin instead, nothing is paid. The payout is public on L1; the bridge learns the coin proof’s public fields and the withdrawal opening. A finalised withdrawal cannot be refunded, so the sender trusts the [bridge](#bridge) to pay it. Fees are not otherwise specified in this version.

#### Lightning withdrawal extension

Implementation consensus version 12 additionally supports a BOLT11 invoice,
amountless or naming exactly the coin's amount, as a withdrawal destination. Its distinct commitment is
`H(0x12 || len(invoice)_le16 || invoice_utf8 || salt)`, with the signed invoice
in canonical lowercase form. The coin's amount is the exact number of whole
satoshis the recipient receives; the withdrawal key and acknowledgement already
bind that amount through the coin leaf. On-chain withdrawal preimages and the
account relations remain unchanged. The wire opening explicitly identifies
on-chain or Lightning, so an invoice never masquerades as an L1 script.

Before spending, the wallet verifies the signed invoice, that any encoded
amount equals the coin's, network, expiry, bridge limits and Lightning availability, and asks the
bridge whether the invoice is already reserved or paid. This check reserves
nothing; admission atomically rejects a hash already used by another claim.
The bridge verifies the claim against its own ledger and requires the same DA
confirmation depth as an on-chain withdrawal. It logs a payment intent before
contacting its funded Lightning node. Finality alone is `lightning_pending`;
`paid` requires a valid preimage for the invoice's payment hash, with the exact
amount checked against the node's response. Recovery looks up the same payment
hash before another attempt. Routing fees come from the bridge under a configured
cap, separately from the coin's value.

The Lightning node must use the same Bitcoin chain as the bridge. BOLT11's
signet prefix alone cannot distinguish custom signets. Invoice expiry or a
failed route after the coin is spent leaves an unpaid claim: this version has
no automatic refund or invoice replacement. The sender relies on the bridge
operator for recovery. This extension retains the implementation's unbacked demo
issuance and stub recursive proofs; it establishes no audited backing or security.

### Notation guide

The formal definitions below use the following notation. Ledger heights count L2 blocks unless explicitly labelled L1.

| Symbol or term | Meaning |
| --- | --- |
| $\sigma$, $\sigma'$ | Input and output account states of a transition |
| $\Sigma$ | The account state committed by a sigil |
| $\xi$ | A sigil: publication key, state commitment, sigil anchor and signature |
| $\mathsf{cm}(\Sigma)$ | A hiding, binding commitment to the complete state |
| $\ell$; $h(\ell)$ | A ledger root; the height of its newest MMR leaf |
| Account anchor, $\Sigma.\mathsf{anchor}$ | Ledger root of the account’s last finalisation, or its genesis root; starts the exclusion interval |
| Sigil anchor, $\xi.\mathsf{anchor}=\ell_t$ | Ledger root at height $t$, through which the exclusion proof establishes non-publication. Consensus may accept the sigil only at heights $t+1$ through $t+A$. |
| Publication root, $\ell_{\mathsf{pub}}$ | Root whose newest block contains the sigil; also the coin proof’s supplied anchor |
| $\pi_{\mathsf{prep}}$ | Prepared-sigil proof, constructed before publication |
| $\Pi_{\mathsf{pub}}$; $\Pi_{\mathsf{excl}}$ | Publication and exclusion proofs |
| $\pi_{\mathsf{hist}}$; $\pi_c$ | Ledger-history proof and coin proof |
| $R$, $N$; $i$ | Sent-coin accumulator root and length; a zero-based coin index |
| $A$; $B$ | Maximum sigil-anchor age and nullifier uniqueness window, in L2 blocks; $A\le B$ |
| L1 confirmation height | Height of the Bitcoin block carrying a sigil or L2 batch; distinct from the ledger’s L2 height |

## Specification

The specification first defines the [data structures](#data-structures) used in payments, then the [ledger](#ledger) that records their finalisation. Read these definitions before the proof relations; return to the field descriptions and parameters as needed.

### Data structures

The definitions begin with the [account](#account) and its [ID](#id), [addresses](#address) and [coins](#coin). These describe the private state and the value an account sends or receives. The [withdrawal commitment](#withdrawal-commitment) addresses a coin to an L1 payout script. The [sigil](#sigil), its [signature](#signature) and the [sigil bundle](#sigil-bundle) describe what is published.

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

The client generates each nullifier key. Every key must be unpredictable to anyone without the client’s secrets, and must be unique to one rotation index of one account. The client may sample it at random or derive it deterministically from its seed, as described under [Genesis key generation](#genesis-key-generation). These are key-generation requirements. No circuit establishes them. Exclusion prevents competing finalisations under a key from the same account anchor. A publication before a later anchor falls outside that exclusion interval. A client whose keys others can predict lets them link its sigils on the DA layer.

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
| $\mathsf{sentCoins}$ | Root $R$ of an append-only Merkle mountain range of outgoing leaves, in sending order, together with its length $N$. $R$ binds $N$: it is $\mathsf{H}(0x0d\,\|\,N_{\mathrm{le64}}\,\|\,p)$, where $p$ is the 32-byte digest of the bagged peaks, and the canonical empty root when $N=0$. The peaks are not part of the state; the client keeps them to append and to open leaves. |

The client retains the data needed for $\mathsf{receivedCoins}$ non-inclusion and update proofs, and the outgoing coins and membership-proof data for $\mathsf{sentCoins}$. An outgoing leaf never changes after it is appended.

A sent coin is **finalised** once a sigil committing to a state whose $\mathsf{sentCoins}$ contains it is published as the first publication of its key at or after the account anchor. That is what a [coin proof](#coin-proofs) shows, from the prepared-sigil statement’s $R$ and $N$ and the sigil’s publication. The account state records no count of finalised coins: no constraint would read one.

<a id="anchor-prefix-invariant"></a>

Every valid account state also satisfies the **anchor-prefix invariant**: $\mathsf{anchor}$ is a prefix of $\mathsf{ledgerState}$. By induction over the [account transitions](#account-transitions), $\mathsf{Genesis}$ sets both to the same root, $\mathsf{Ratchet}$ sets both to the publication root, and every other transition preserves $\mathsf{anchor}$ and either preserves $\mathsf{ledgerState}$ or replaces it with a root it is a prefix of. The account anchor therefore lies in the history of every root that extends $\mathsf{ledgerState}$, and its height $h(\mathsf{anchor})$ is a height in that history.

#### ID

An account ID is:

$$
\mathsf{id}=\mathsf{H}_{\mathsf{id}}(\ell,P,\mathsf{salt}),
$$

where $\mathsf{H}_{\mathsf{id}}$ is the account-ID domain-separated hash. Here, $\ell$ is the ledger root at which the account is created, $P$ is its genesis publication key, and $\mathsf{salt}$ is a secret.

The ledger root binds the account to a point in ledger history. The genesis key fixes the account’s first nullifier. The salt prevents recovering the ID from the published key and the public ledger roots.

#### Address

An address is a hiding, binding commitment to an account ID, the **blinded ID**:

$$
\mathsf{addr}=b=\mathsf{H}_{\mathsf{bid}}(\mathsf{id},r),
$$

where $\mathsf{H}_{\mathsf{bid}}$ is a domain-separated hash and $r$ is secret blinding randomness. Multiple diversified addresses may commit to the same ID using different blinding randomness. An address is 32 bytes. It is what a coin pays.

A wallet pairs each address with a **mailbox key** $Q$, a BIP340 public key whose secret the recipient holds. The pair $(Q,b)$ is the address’s **mailbox opening**, and

$$
\mathsf{mailbox}=\mathsf{H}_{\mathsf{addr}}(Q,b)
$$

names the address’s mailbox at a courier, where $\mathsf{H}_{\mathsf{addr}}$ is a domain-separated hash. Anyone who holds the opening can recompute the mailbox and verify that it commits to $Q$. A BIP340 signature under $Q$ authenticates control of the key. A repeated $Q$ can link openings, as described in [Mailbox keys](#mailbox-keys). The mailbox key belongs to the wallet and the courier: it is not part of the account state, and no relation reads it. Only the signed request or contact card that carries both binds $Q$ to $b$.

To receive a coin, the recipient proves that the coin’s address opens to the receiving account’s ID: one hash evaluation.

#### Coin

A coin contains:

* **$\mathsf{coinID}$**: The 32-byte identifier under which the recipient records the coin. For an account coin, [Send](#send-outgoing-coin) derives it from the sender’s state and commits it in the outgoing leaf. For a [deposit coin](#deposit-coin), consensus derives it from the deposit’s outpoint under a separate domain. Neither is chosen freely by a sender.
* **$\mathsf{recipient}$**: The recipient’s address, or a withdrawal commitment.
* **$\mathsf{value}$**: An integer amount in satoshis, bounded by $\mathsf{MAX\_MONEY}$. Zero is permitted.
* **$\mathsf{anchor}$**: A ledger root under which the coin is proved finalised, supplied by the coin proof.

The immutable outgoing leaf of a coin, in an account’s or a deposit account’s $\mathsf{sentCoins}$, consists of $(\mathsf{coinID},\mathsf{recipient},\mathsf{value})$. It has no anchor. The sender identity and authenticated append index in the derivation distinguish debits from different accounts and successive debits from the same account, including payments with equal terms. The coin proof establishes membership of the leaf without disclosing the sender state used to derive its identifier.

The account and deposit derivations use different one-byte tags, so their preimages never coincide. Giving an account coin the identifier of a deposit, or of another account’s coin, requires a hash collision. A sender therefore cannot make another party’s coin unreceivable by sending the same recipient a coin with its identifier first.

The coin proof supplies the publication root of a sigil that finalises the coin. This may be later than the publication that first finalised it. Outgoing entries never change or leave the account’s accumulator, so every later sigil of the same account finalises them too.

The receiver records the supplied anchor, but replay protection uses only $\mathsf{coinID}$. A later proof of the same coin ID under a different anchor does not make it receivable again.

#### Withdrawal commitment

A **withdrawal commitment** $w=\mathsf{H}_{\mathsf{wd}}(\mathsf{len}(s)\,\|\,s\,\|\,r)$ is a hiding, binding commitment to a raw L1 output script $s$, using a uniformly random 32-byte salt $r$. It replaces an address in the coin’s $\mathsf{recipient}$ field. Domain separation from the address commitment prevents a value from opening as both.

The **withdrawal key** is $\mathsf{H}(0x0f\,\|\,\mathsf{coinID}\,\|\,\mathsf{recipient}\,\|\,\mathsf{value}_{\mathrm{le64}})$, using the same byte-string hash as [Send](#send-outgoing-coin). It hashes the outgoing leaf’s fields under a dedicated tag. The binding commitment $w$ fixes the script. Independently valid debits with the same commitment and amount have distinct coin identifiers and withdrawal keys.

The bridge records paid coins under this key. A replacement handoff or a later proof of the same immutable leaf has the same key, so the bridge pays the debit at most once.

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

Consensus verifies the signature of every published sigil other than the deposit sigil. The $\mathsf{sigilRoot}$ leaf of an accepted sigil binds its $\mathsf{nullifier}$, $\mathsf{cm}$, $\mathsf{anchor}$ and the nonce $R$, but not the response $s$, which publishers aggregate away (see [Publisher](#publisher)). These four are the **leaf-bound fields**. Wherever a publication proof is said to open the exact sigil, it opens a leaf with the same leaf-bound fields.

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
(\mathsf{coinID},\mathsf{recipient},\mathsf{value})
=(\mathsf{H}_{\mathsf{dep}}(\mathsf{txid},\mathsf{vout}),\ \mathsf{address},\ \mathsf{value}).
$$

$\mathsf{H}_{\mathsf{dep}}$ is the byte-string hash of [Send](#send-outgoing-coin) over a 37-byte preimage:

$$
\mathsf{H}_{\mathsf{dep}}(\mathsf{txid},\mathsf{vout})=\mathsf{H}(0x30\,\|\,\mathsf{txid}\,\|\,\mathsf{vout}_{\mathrm{le32}}).
$$

$\mathsf{txid}$ is the transaction’s 32-byte hash in Bitcoin’s internal byte order, the order an outpoint serialises it in and the reverse of its usual hex display. $\mathsf{vout}$ is the output index as an unsigned 32-bit little-endian integer, as in an outpoint. For the genesis coinbase transaction, $\mathsf{txid}$ displayed as `4a5e1e4b…7afdeda33b`, the identifier is `788d300ad36c2924f7350e88d8336837463b1cf6a8b6d5812f81e3047079b4d1` for $\mathsf{vout}=0$ and `d9151cc00eb10b18cf2a114f68e9190b4a1032785855e9bf4f79363688d6e2f7` for $\mathsf{vout}=1$; the second fixes the byte order of $\mathsf{vout}$. The tag $0x30$ is reserved for deposit identifiers in the [tag registry](protocol.md#hashing). It differs from every other tag of the protocol, in particular from the $0x22$ of an account coin’s identifier, so no account coin has a deposit’s identifier. Distinct outpoints give distinct identifiers. The leaf has the same form as an account’s outgoing leaf. The deposit coins of an L1 block are ordered by (transaction index, $\mathsf{vout}$).

#### Deposit account

Consider an L1 block with at least one deposit output, whose deposits enter the ledger in the L2 block at height $h$. Let $\ell$ be the ledger root at height $h-1$. That L2 block is the one derived from the L1 block; deposits are defined under L1 sequencing only (see [Future work](#future-work)). The block’s **deposit account state** $\Sigma_{\mathsf{dep}}$ is a function of $\ell$ and the block’s deposit outputs alone:

* $\mathsf{pubkey}:=\mathsf{nullifier}:=P_{\mathsf{dep}}(\ell)$, a nothing-up-my-sleeve point, the hash-to-curve of $\ell$ under a protocol domain separator, so that nobody can sign for the deposit account. Consensus and the coin proof both compute it from $\ell$; it is never a free witness. The account is never ratcheted, so its $\mathsf{nullifier}$ is unused.
* $\mathsf{id}:=\mathsf{H}_{\mathsf{id}}(\ell,P_{\mathsf{dep}}(\ell),\mathsf{salt}_{\mathsf{dep}})$, where $\mathsf{salt}_{\mathsf{dep}}$ is a protocol constant.
* $\mathsf{anchor}:=\mathsf{ledgerState}:=\ell$.
* $\mathsf{balance}:=0$ and $\mathsf{receivedCoins}$ the canonical empty root.
* $\mathsf{sentCoins}$ contains the block’s deposit coins in order, with $N$ their number.

Its commitment $\mathsf{cm}(\Sigma_{\mathsf{dep}})$ uses a protocol-constant blinding, so every party computes the same value. The account hides nothing, and anyone can prove its coins. It has no account-validity proof and needs none, since it is never the input of a transition. The deposit coin proof establishes it through the deposit sigil instead.

#### Deposit sigil

Consensus finalises the deposit account by inserting the **deposit sigil**

$$
\xi_{\mathsf{dep}}=(P_{\mathsf{dep}}(\ell),\ \mathsf{cm}(\Sigma_{\mathsf{dep}}),\ \ell,\ \bot)
$$

as the first accepted sigil of block $h$. It carries no signature: consensus produces it from the L1 block, and every full node recomputes it. Its anchor is the root at height $h-1$, so it satisfies the anchor-age rule. Its nullifier is specific to $\ell$, so it never collides within the uniqueness window. No other sigil can carry a deposit key. None can be signed for it, and consensus accepts no unsigned sigil from a publisher.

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

Types appear in strictly increasing order, once each.

An unknown even type is refused and an unknown odd type skipped, so later versions can add optional fields.

Requests may contain up to 1023 characters. Exceeding 90 characters slightly reduces the checksum guarantees.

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
* **Accumulator lengths and indices**: Unsigned 64-bit integers. Appends must not overflow the length.

Balance arithmetic is integer arithmetic without modular wraparound. Every output balance is range-checked. These bounds do not replace bridge issuance accounting.

### Ledger

The ledger is defined from its [blocks](#blocks) upward: the [accumulator](#ledger-accumulator) commits to their history, the [consensus rules](#consensus-rules) determine which sigils enter it, and the [parameters](#parameters) set the acceptance and retention windows. Read them in this order to understand the roots used by the relations.

#### Blocks

The ledger is an append-only sequence of L2 blocks (see [L2 blocks and sequencing](#l2-blocks-and-sequencing)). Each block contains its accepted sigils, led by a deposit sigil if it carries the deposits of an L1 block. Consensus enforces nullifier uniqueness over the $B$-block window (see [Parameters](#parameters)).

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

* $\mathsf{daBlockHeight}$ is the block’s height. Under L1 sequencing, it is the height of the DA block carrying the accepted sigils. It therefore increases from one L2 block to the next, not necessarily by one. Under validator sequencing, it is the block’s ordinal (see [L2 blocks and sequencing](#l2-blocks-and-sequencing)).
* $\mathsf{smtRoot}$ commits to the set of nullifiers in the most recent $B$ Shielded CSV blocks.
* $\mathsf{sigilRoot}$ commits to the ordered list of accepted sigils in the current block, the deposit sigil first. Each published sigil is recorded there together with the key of the publisher that submitted it, so the ledger says who published every published sigil it accepted.

The Shielded CSV height is the leaf’s zero-based MMR index, also called the block’s ordinal.

The MMR starts with a genesis leaf at height $0,$ containing no sigils. Where a block’s leaf has its sigil root, the genesis leaf has the network identity $\mathsf{net}$ (see [Parameters](#parameters)):

$$
\mathsf{hash}(
0
\parallel
\mathsf{emptySmtRoot}
\parallel
\mathsf{net}
).
$$

A network identity and a sigil root are hashes under different domain separators, so the genesis leaf is no block’s leaf. Every ledger root commits to the genesis leaf, so two networks with different identities have no root in common. An account ID, a sigil’s anchor, a coin’s anchor and every proof bind a ledger root, and therefore belong to one network.

Accumulator encodings must bind their structure, lengths, and indices. Empty leaves, occupied leaves, and internal nodes must have unambiguous encodings.

#### Consensus rules

Let $h(\ell)$ denote the height of the newest MMR leaf in ledger root $\ell$. The SMT at height $n$ contains nullifiers from blocks $(n-B,n].$ When validating a sigil in block $n$, consensus rejects its nullifier if it appears in a prior block in that interval or in an earlier accepted sigil in block $n$. Candidate sigils are processed in a deterministic order, the deposit sigil, if any, first. Under L1 sequencing the order is the one fixed for the DA block. Under validator sequencing it is the order the validator’s L2 block lists them. Only accepted sigils enter $\mathsf{sigilRoot}$ and the nullifier set. Consensus accepts a published sigil only with a valid signature. The deposit sigil, which it constructs itself, is the only unsigned one (see [Deposit sigil](#deposit-sigil)).

Consensus accepts published sigils only from the deployment’s publisher (see [Parameters](#parameters)). Under L1 sequencing, it reads only bundles signed by the publisher key and ignores every other bundle. The DA layer is open, so without this rule anyone could publish sigils directly. The [publisher](#publisher)’s receipts depend on it in two ways:

* A receipt promises that consensus will accept the sigil. The publisher can keep that promise only if no published sigil can reach the ledger without passing through it.
* A different sigil published under a receipted sigil’s nullifier while the receipt is live, in the blocks $(a,a+A]$ after its anchor height $a$, shows that the publisher broke its promise (see [Security considerations](#security-considerations)). A later one shows nothing by itself: the receipted sigil may have been accepted first, or the promise broken already by its absence. If senders could publish directly, the sender could have posted that sigil itself.

Under validator sequencing, consensus reads only L2 blocks the validator signed. The validator’s signature covers the network identity, the block’s height, its sigils and the ledger root after it, so a block counts only on the network the validator signed it for, at the height and with the contents the validator gave it. Under this mode the validator is the publisher: a block carries its sigils in the canonical encoding of a bundle’s sigils, with no publisher key or signature, and consensus attributes them to the validator key.

In both modes the rule concerns published sigils. A deposit sigil enters its block without a publisher, since consensus builds it from L1.

A ledger-history proof establishes that one root is a prefix of another. Prefix proofs may be reflexive: a root is a prefix of itself.

#### Parameters

* **Sequencing mode**: L1 sequencing or validator sequencing (see [L2 blocks and sequencing](#l2-blocks-and-sequencing)), fixed per deployment as a consensus parameter.
* **Protocol version**: A number naming the consensus rules and encodings a deployment runs. A change to either takes a new version.
* **DA identifier** $\mathsf{daId}$: On Bitcoin, the **DA marker** is a configured hex string encoding a whole-byte txid prefix. A transaction is a candidate for a published sigil bundle or validator batch only if its txid, in standard display byte order, starts with the decoded prefix. An empty marker matches every txid. A matching transaction must still carry a publication that passes the consensus checks for its sequencing mode.

  For network identity derivation, encode the marker as its configured UTF-8 text preceded by its byte length as a 32-bit little-endian integer. For example, `5c05` and `5C05` match the same txids and derive different network identities.
* **Network identity** $\mathsf{net}$: Names one ledger history:

  $$
  \mathsf{net}=\mathsf{H}_{\mathsf{net}}(\mathsf{version},\ A,\ B,\ \mathsf{mode},\ \mathsf{daId},\ P_{\mathsf{pub}},\ P_{\mathsf{seq}}),
  $$

  a domain-separated hash of the protocol version, $A$ and $B$, the sequencing mode, the DA identifier, the publisher key $P_{\mathsf{pub}}$ and the sequencer’s key $P_{\mathsf{seq}}$. The sequencer’s key is the validator key under validator sequencing, where the validator orders the blocks, and absent under L1 sequencing, where the L1 does; the encoding tells an absent key from every key. Under validator sequencing the publisher key is the validator key too. Under L1 sequencing the identity does not name the validator, and whose root signatures a client accepts is settled by the validator key it is configured with: rotating that key is an update of every client’s trusted configuration and leaves the identity and the genesis leaf unchanged, whereas under validator sequencing a new validator key is a new network. The genesis leaf commits the identity (see [Ledger accumulator](#ledger-accumulator)), and the validator signs it with every root and every L2 block. Full nodes and light clients are configured with the same values and derive the identity themselves.

  Independent ledger deployments must differ in at least one committed parameter. The L1 chain, DA scan origin and bridge script are outside the identity preimage. Deployments that differ only in those settings use distinct DA identifiers.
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
  * Let $t$ be the height of the sigil’s signed anchor. $\mathsf{PrepareSigil}$ requires the exclusion endpoint to be that same root. Consensus requires $1\le n-t\le A$, and $\mathsf{verifySigil}$ requires $1\le n-t\le B$. With $A\le B$, the original preparation meets the publication-gap check through the last admissible block. If $A>B$ were permitted, a sigil landing at $B<n-t\le A$ would fail that check in both the coin proof and ratchet relations. A later endpoint requires a different signed sigil and a publication of that sigil, subject to the [replacement rules](#signing-and-retries).
* **$B'\ge B$ (retention)**: A node-local storage bound, not a consensus parameter. Keeping exactly $B$ blocks suffices to maintain and restore the live uniqueness window. Larger retention permits rebuilding older window snapshots. It changes neither sigil acceptance nor ledger roots. Historical proof availability needs each snapshot's whole $B$-block window, or snapshots stored separately, so $B'$ retained blocks do not imply $B'$ blocks of snapshot availability.

## Relations

Start with the [shared verification rules](#shared-verification-rules), which establish root authentication and state binding. The [subroutines](#subroutines) provide reusable checks for the [account transitions](#account-transitions). The final group describes [sigil preparation and coin proofs](#sigil-preparation-and-coin-proofs), connecting ledger evidence to the coins recipients can credit.

The notation $h(\ell)$ and the consensus rules the relations rely on are those of [Consensus rules](#consensus-rules). Transition inputs implicitly include the predecessor proofs described under [Account-proof binding](#account-proof-binding).

### Shared verification rules

[Root authentication](#root-authentication) explains why a proof of history extension needs an authenticated endpoint. [Account-proof binding](#account-proof-binding) then defines what every recursive account proof must certify. Both rules apply to all the relations below.

#### Root authentication

A history proof establishes extension, not consensus validity. Clients authenticate an adopted ledger root $\ell$ using the validator’s Schnorr signature over $\mathsf{H}_{\mathsf{root}}(\mathsf{net},\ell)$, a domain-separated hash of the [network identity](#parameters) and the root whose separator differs from those of a signed bundle, a signed block and a receipt. A client derives $\mathsf{net}$ from its own parameters and rejects a signature that does not verify under it, as one made for another network does not. Clients authenticate earlier roots through history proofs linking them to that adopted root.

Account proofs bind their $\mathsf{ledgerState}$ to their proof statement. Clients must not treat an account proof as anchored to an authenticated ledger unless that bound root is authenticated. Proving it a prefix of an authenticated root suffices.

Coin proofs bind the supplied coin anchor to the proven finalisation. The $\mathsf{Receive}$ relation establishes that this anchor lies in the receiving account’s updated ledger history.

#### Account-proof binding

Each account-validity proof binds the complete account state through a hiding, binding state commitment:

$$
C_\sigma=\mathsf{cm}(\sigma).
$$

It also binds any exposed account fields, including its ledger root, to that same state.

Every non-genesis transition:

1. recursively verifies a predecessor proof: an account-validity proof, or for $\mathsf{Ratchet}$ a prepared-sigil proof $\pi_{\mathsf{prep}}$, which certifies the committed state $\Sigma$ through $\xi.\mathsf{cm}$ (see [Prepare sigil](#prepare-sigil));
2. checks that its private input account state opens the commitment certified by that proof;
3. enforces the transition’s constraints; and
4. produces a proof attesting to the validity of the complete output state.

$\mathsf{Genesis}$ is the only account-validity base case. $\mathsf{PrepareSigil}$ produces no account state (see [Prepare sigil](#prepare-sigil)). The deposit account has no account-validity proof: a deposit coin is proved through the deposit sigil by the coin proof’s deposit case.

$\mathsf{Receive}$ additionally verifies a coin proof bound to the exact incoming coin.

The predecessor proofs and commitment-opening witnesses are implicit in the relation inputs below.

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

Checks that a prepared sigil was published close enough after its exclusion endpoint. It is then the first publication of its key at or after the account anchor. $\xi$ and $\ell_t$ are taken from the statement of a $\pi_{\mathsf{prep}}$ that the caller has verified. That proof already ties $\xi$ to its committed state and proves the key unpublished from the account anchor through $t=h(\ell_t)$.

$$
\mathsf{verifySigil}
(\xi,\ell_t,\Pi_{\mathsf{pub}},\ell_{\mathsf{pub}},\pi_t)
$$

**Arguments**

| Field | Meaning |
| --- | --- |
| $\xi$, $\ell_t$ | Sigil and exclusion endpoint from the verified prepared-sigil statement. |
| $\Pi_{\mathsf{pub}}$, $\ell_{\mathsf{pub}}$ | Publication proof and root. |
| $\pi_t$ | Proof that $\ell_t$ is a prefix of the publication root. |

**Checks**

1. $\Pi_{\mathsf{pub}}$ proves inclusion of the exact sigil in the $\mathsf{sigilRoot}$ at height $n$, where $n=h(\ell_{\mathsf{pub}}).$ The opened leaf carries $\xi$’s [leaf-bound fields](#signature): $\xi.\mathsf{nullifier}$, $\xi.\mathsf{cm}$, $\xi.\mathsf{anchor}$ and the nonce $R$ of $\xi.\mathsf{sig}$. $\xi.\mathsf{sig}$ is not verified.
2. The history proof $\pi_t$ shows that $\ell_t$ is a prefix of $\ell_{\mathsf{pub}}$. The authenticated prefix leaf count determines the ordinal $t$ of the exclusion endpoint.
3. The publication block follows the exclusion endpoint by at most $B$ blocks: $1\le n-t\le B.$ The exclusion interval $\mathsf{PrepareSigil}$ proves and consensus’s uniqueness window then together cover every possible earlier publication, from the account anchor through publication.

$\mathsf{verifySigil}$ reads no account state: its inputs are a sigil, two ledger roots and the proofs linking them. Anyone who holds $\pi_{\mathsf{prep}}$ can therefore run it once the sigil is published.

### Account transitions

[Genesis](#1-genesis) creates the initial state. An account can then [update its ledger view](#2-update-ledger-state), [send coins](#3-send-outgoing-coin), [ratchet after publication](#4-ratchet), or [receive coins](#5-receive-incoming-coin). Each entry presents its public statement, private witness and constraints in that order.

Each account transition exposes the commitment to its complete output state and that state’s ledger root. The tables below list these public statements explicitly. Other account fields remain private unless explicitly exposed. Public fields of a recursively verified predecessor proof are private witnesses to the enclosing proof unless its own statement exposes them.

Protocol parameters, including the uniqueness window $B$, are verifier-supplied configuration. Each recursive verification of an account, prepared sigil, or coin proof uses the same configured $B$ as its enclosing verifier. In particular, the $B$ used to check exclusion snapshot coverage must equal the ledger’s actual uniqueness window. Authenticated snapshots establish their contents, so the verifier still needs the configured window to determine how many blocks they cover. $B$ is thus a public input to every such verification, fixed by the verifier’s configuration. The statement tables below list the fields a proof exposes and do not repeat it. Root authentication remains external to these relations (see [Root authentication](#root-authentication)).

These relations produce a new account state. Genesis is the base case; every other transition verifies a predecessor proof.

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
| Next nullifier key | Ephemeral public key not used before, generated by the client. |
| $\sigma$ | Complete output state and its commitment opening. |

**Constraints**

1. Set $\sigma.\mathsf{id}:=\mathsf{H}_{\mathsf{id}}(\ell,P,\mathsf{salt})$.
2. Set $\sigma.\mathsf{ledgerState}:=\ell$.
3. Set $\sigma.\mathsf{anchor}:=\ell$.
4. Set $\sigma.\mathsf{balance}:=0$.
5. Set $\sigma.\mathsf{pubkey}:=P$.
6. Set $\sigma.\mathsf{nullifier}$ to the supplied next key.
7. Set $\mathsf{receivedCoins}$ to its canonical empty root.
8. Set $\mathsf{sentCoins}$ to its canonical empty root, with $N=0$.

No transition changes $\mathsf{id}$. Only $\mathsf{Ratchet}$ changes $\mathsf{pubkey}$ or $\mathsf{anchor}$. Hence the ID fixes both the account’s first publication key and the start of its first exclusion interval.

> **Soundness note.** Two genesis states with the same ID carry the same publication key $P$ and account anchor $\ell$. The first publication of $P$ at or after $\ell$ excludes every later one, via $\mathsf{PrepareSigil}$’s exclusion proof and $\mathsf{verifySigil}$’s bound. At most one of them is therefore finalised. A coin credited to both is therefore spent at most once.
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
| $c$ | Outgoing coin: its identifier, recipient and value. |
| Append witness | Accumulator append evidence, if required. |
| $\sigma\prime$ | Complete output state and its commitment opening. |

**Constraints**

1. Constrain $0\le c.\mathsf{value}\le\mathsf{MAX\_MONEY}$.
2. Check $\sigma.\mathsf{balance}\ge c.\mathsf{value}$.
3. Set $\sigma'.\mathsf{balance}=\sigma.\mathsf{balance}-c.\mathsf{value}$.
4. Compute the coin identifier from the sender state after the debit and before the append, using the input’s authenticated sent count $N$.
   $$
   \begin{aligned}
   d &= \mathsf{H}(0x21\,\|\,\sigma.\mathsf{id}\,\|\,\sigma'.\mathsf{balance}_{\mathrm{le64}}\,\|\,\sigma.\mathsf{pubkey}),\\
   c.\mathsf{coinID} &= \mathsf{H}(0x22\,\|\,d\,\|\,N_{\mathrm{be64}}\,\|\,c.\mathsf{recipient}\,\|\,c.\mathsf{value}_{\mathrm{le64}}).
   \end{aligned}
   $$
   $\mathsf{H}$ is the protocol’s [byte-string hash](protocol.md#hashing). The constants are one-byte tags. The account ID, x-only public key, recipient and digest $d$ are each 32 bytes. The balance, index and value are unsigned 64-bit integers with the indicated byte order.
5. Prove that the outgoing leaf $(c.\mathsf{coinID},c.\mathsf{recipient},c.\mathsf{value})$ is appended at index $N$ to $\mathsf{sentCoins}$, preserving every existing leaf.
6. Set the new authenticated length to $N+1$, without overflow.
7. Preserve all other account fields.

The outgoing leaf has no anchor, so $\mathsf{Send}$ constrains none. A coin’s anchor is supplied by its [coin proof](#coin-proofs).

<a id="ratchet"></a>

#### 4. Ratchet

$\mathsf{Ratchet}$ applies a successful publication. Its predecessor proof is the $\pi_{\mathsf{prep}}$ that prepared the sigil, not an account-validity proof. The input state $\Sigma$ must open $\xi.\mathsf{cm}$, which $\pi_{\mathsf{prep}}$ certifies.

**Public statement**

| Field | Meaning |
| --- | --- |
| $C_{\sigma\prime}=\mathsf{cm}(\sigma\prime)$ | Commitment to the complete output state. |
| $\sigma\prime.\mathsf{ledgerState}$ | Publication ledger root $\ell_{\mathsf{pub}}$. |

**Private witness**

| Field | Meaning |
| --- | --- |
| $\Sigma$ | Committed input state and its commitment opening. |
| $\pi_{\mathsf{prep}}$ | Prepared-sigil proof exposing $\xi$ and $\ell_t$ to this relation. |
| $\Pi_{\mathsf{pub}}$, $\ell_{\mathsf{pub}}$ | Publication proof and root. |
| $\pi_t$, $\pi_{\mathsf{hist}}$ | History proofs from $\ell_t$ and $\Sigma.\mathsf{ledgerState}$ to the publication root. |
| $\sigma\prime$ | Complete output state and its commitment opening. |

**Constraints**

1. Execute $\mathsf{verifySigil}(\xi,\ell_t,\Pi_{\mathsf{pub}},\ell_{\mathsf{pub}},\pi_t)$.
2. Execute $\mathsf{updateLedgerState} (\Sigma,\sigma',\ell_{\mathsf{pub}},\pi_{\mathsf{hist}}).$
3. Set $\sigma'.\mathsf{anchor}:=\ell_{\mathsf{pub}}$.
4. Set $\sigma'.\mathsf{pubkey}:=\Sigma.\mathsf{nullifier}$.
5. Set $\sigma'.\mathsf{nullifier}$ to the supplied next key, an ephemeral public key the client has not used before.
6. Preserve $\mathsf{id}$, $\mathsf{balance}$, $\mathsf{receivedCoins}$, and $\mathsf{sentCoins}$, both root and length.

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
| Address opening | Blinding randomness $r$ of the recipient address. |
| $\pi_{\mathsf{hist}}$ | Ledger-history proof, when needed. |
| $\pi_{\mathsf{abs}}$ | Non-inclusion proof for $c.\mathsf{coinID}$. |
| $\sigma\prime$ | Complete output state and its commitment opening. |

**Constraints**

1. Recursively verify $\pi_c$, bound to the exact coin and supplied anchor.
2. Verify that $\mathsf{c.recipient}=\mathsf{H}_{\mathsf{bid}}(\sigma.\mathsf{id},r)$.
3. Verify that the coin identifier authenticated by $\pi_c$ is absent from $\sigma.\mathsf{receivedCoins}$. A new publication proof or anchor for the same debit uses the same key.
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

The history check always places the coin anchor in the history of the output account’s ledger root. Only the first case changes that root. A withdrawal commitment has no opening as an address, so the opening constraint rejects a withdrawal coin for every account.

### Sigil preparation and coin proofs

[Prepare sigil](#1-prepare-sigil) certifies the committed state before publication. [Publication proofs](#2-publication-proofs) and [exclusion proofs](#3-exclusion-proofs) establish finalisation, and [coin proofs](#4-coin-proofs) let recipients credit the finalised coins. Read preparation first to understand what can be proved before the sigil lands.

<a id="prepare-sigil"></a>

#### 1. Prepare sigil

$\mathsf{PrepareSigil}$ proves, before publication, everything about a sigil that does not depend on where it lands. Whether it is ever published, and where, is checked later by $\mathsf{verifySigil}$. It is not an account transition and produces no account state. Its proof $\pi_{\mathsf{prep}}$ is the predecessor of the $\mathsf{Ratchet}$ that applies the sigil. Every account coin proof for a coin the sigil finalises verifies it.

**Public statement**

| Field | Meaning |
| --- | --- |
| $\xi$ | Exact sigil committing to the prepared state. |
| $\ell_t$ | Exclusion endpoint root, with $t=h(\ell_t)$. |
| $R$, $N$ | Root of $\Sigma.\mathsf{sentCoins}$ and the length it binds. |

**Private witness**

| Field | Meaning |
| --- | --- |
| $\Sigma$ | Complete prepared state and its commitment opening. |
| Account-validity proof | Proof certifying the complete state $\Sigma$. |
| $\Pi_{\mathsf{excl}}$ | Exclusion evidence, including snapshot authentication and history proofs. |
| $\pi_{\mathsf{state}}$ | History proof from $\Sigma.\mathsf{ledgerState}$ to $\ell_t$. |

**Constraints**

1. Verify the account-validity proof of $\Sigma$, bound to its complete state commitment.
2. Verify $\pi_{\mathsf{state}}$: $\Sigma.\mathsf{ledgerState}$ is a prefix of $\ell_t$. This binds the account’s received value to the publication history through $\mathsf{verifySigil}$’s later link from $\ell_t$ to $\ell_{\mathsf{pub}}$, without requiring $\mathsf{Ratchet}$.
3. $\xi.\mathsf{nullifier}=\Sigma.\mathsf{pubkey}$.
4. $\xi.\mathsf{cm}=\mathsf{cm}(\Sigma)$, using the private commitment opening.
5. $\xi.\mathsf{anchor}=\ell_t$. Consensus anchor freshness and exclusion freshness must refer to the same endpoint. A receipt alone does not establish this equality.
6. $\Pi_{\mathsf{excl}}$ proves that $\Sigma.\mathsf{pubkey}$ is absent from SMT snapshots at heights $h_1<\dots<h_m, m\ge1.$ The snapshots cover the interval from the account anchor through $t$, inclusive:
   $$
   \begin{align*}
   h(\Sigma.\mathsf{anchor})\le h_1 &<h(\Sigma.\mathsf{anchor})+B,\\
   h_{j+1}-h_j &\le B,\\
   h_m &= t.
   \end{align*}
   $$
   Each snapshot is authenticated under $\ell_t$ or under a prefix of $\ell_t$, shown by a history proof. The bound uses $h(\Sigma.\mathsf{anchor})$ as a height in the history of $\ell_t$. That is sound because $\Sigma.\mathsf{anchor}$ is a prefix of $\ell_t$: it is a prefix of $\Sigma.\mathsf{ledgerState}$ by the [anchor-prefix invariant](#anchor-prefix-invariant), which constraint 1 certifies for $\Sigma$, and constraint 2 shows $\Sigma.\mathsf{ledgerState}$ a prefix of $\ell_t$. Open the newest leaf under the account anchor to authenticate its height. The invariant establishes the prefix relationship without another consistency proof.
7. Expose the root $R$ and length $N$ of $\Sigma.\mathsf{sentCoins}$, as the opened state commitment holds them.

$R$ and $N$ are public so that the sender proves its state once per sigil, however many coins the sigil finalises. Each coin is then proved by a membership opening under $R$ at an index below $N$, which any holder of the handoff completes without the sender (see [Coin proofs](#4-coin-proofs)). A payment to many recipients costs one $\pi_{\mathsf{prep}}$, not one proof over the sender’s state per coin.

Everything else about $\Sigma$ stays private. That includes $\Sigma.\mathsf{anchor}$, the publication root of the account’s previous sigil. Exposing it would name the block of the sender’s previous finalisation to every recipient.

Finalising again without appending leaves repeats the same $R$ and $N$. An identical nonempty root directly links the two snapshots. Otherwise $R$ alone links nothing: it is one digest over the count and the bagged peaks (see [Account](#account)), it changes with every append, and the peaks are not exposed. What can then link two finalisations of one account is the membership paths recipients hold. A path consists of the sibling subtree hashes from the leaf up to the peak of its mountain, the peaks to the left of that mountain, and one digest covering the peaks to its right. A complete subtree’s hash never changes once its leaves are appended. Two paths opened under different roots of the same account can therefore contain the same subtree hash at the same position, or one can contain a hash the other’s holder computes from its own leaf and path. Such a match is evidence of shared sent-coin history. Whether one occurs depends on the positions of the two leaves and the appends between them. A single later path can also reveal an earlier root: when the second leaf is appended, its sibling gives the sole peak needed to reconstruct the one-leaf root. A path reveals no other coin’s identifier, recipient or value, since leaves and subtrees appear only as hashes. $N$ is the account’s lifetime sent-coin count at that finalisation. Once two finalisations are linked and ordered, the difference in $N$ gives the number of coins appended between them.

<a id="publication-proofs"></a>

#### 2. Publication proofs

**Public statement**

| Field | Meaning |
| --- | --- |
| $\xi$ | Published sigil, by its [leaf-bound fields](#signature). |
| $\ell_{\mathsf{pub}}$ | Root whose newest block contains the sigil. |

**Proof data**

| Field | Meaning |
| --- | --- |
| Sigil membership path | Opens the sigil under the block’s $\mathsf{sigilRoot}$. |
| Block leaf and MMR path | Open the newest block under the publication root. |

**Checks**

A publication proof authenticates:

1. the sigil’s leaf-bound fields as a leaf of a block’s $\mathsf{sigilRoot}$; and
2. that block’s MMR leaf as the newest leaf under $\ell_{\mathsf{pub}}$.

The check is hash-only. It does not verify $\xi.\mathsf{sig}$, and the response $s$ is no part of the leaf.

A sigil has one as soon as it is L2-confirmed (see [Confirmations](#confirmations)). Under L1 sequencing that is once the DA block carrying it exists. Under validator sequencing it is as soon as the validator signs the block’s root, before it posts the block.

A lookup for a prepared sigil specifies its publication key $\xi.\mathsf{nullifier}$ and its exclusion endpoint $\ell_t$. Both are in the statement of $\pi_{\mathsf{prep}}$, so a party holding only $\pi_{\mathsf{prep}}$ can make it. The service returns the first publication after $\ell_t$. Service behaviour is not trusted. The client verifies publication and exclusion proofs, and a publication other than the prepared sigil itself fails $\mathsf{verifySigil}$.

<a id="exclusion-proofs"></a>

#### 3. Exclusion proofs

**Public statement**

| Field | Meaning |
| --- | --- |
| Publication key | Key whose absence is claimed. |
| Requested interval | Inclusive start and endpoint heights. |
| $\ell_t$ | Root authenticating the exclusion endpoint and snapshot history. |

**Proof data**

| Field | Meaning |
| --- | --- |
| SMT non-membership paths | Prove the key absent from each selected snapshot. |
| Snapshot heights and roots | Identify the uniqueness windows covering the requested interval. |
| Authentication and history proofs | Bind snapshots to $\ell_t$ or a prefix of it. |

For a publication key and requested interval, the vRPC selects authenticated SMT snapshots whose windows cover that interval and proves non-membership in each snapshot.

**Checks**

1. Check snapshot heights.
2. Check that the snapshot windows cover the requested interval.
3. Verify authentication under the exclusion endpoint $\ell_t$ or a prefix of it.

<a id="coin-proofs"></a>

#### 4. Coin proofs

Both cases below expose the same public statement. The [account-coin case](#finalised-account-coin-proof) opens a coin in the state certified by the prepared-sigil proof; the [deposit case](#deposit-coin-proof) reconstructs the public deposit state and proves its sigil was published. Read the shared statement first, then the witness and constraints for the relevant case.

**Public statement (both cases)**

| Field | Meaning |
| --- | --- |
| $\mathsf{coinID}$ | Identifier in the opened leaf: derived by $\mathsf{Send}$ for an account coin, and from the outpoint for a deposit coin. |
| $\mathsf{value}$, $\mathsf{recipient}$ | Value and recipient of the opened coin. |
| $\mathsf{anchor}$ | Supplied publication root under which the coin is finalised. |
| $R$, $N$ | Sent-coin accumulator root, and the length it binds, under which the leaf is opened. |

$\mathsf{Receive}$ verifies a coin proof under a single verification key. The proof establishes one of the two cases below and binds the coin identifier and terms to its leaf (see [Coin](#coin)).

$R$, $N$ and the anchor are the same for every coin one sigil finalises. One $\pi_{\mathsf{prep}}$ and one publication proof therefore serve all of that sigil’s coin proofs. This is why $R$ and $N$ are public: a batch payment costs the sender one proof over its state, and each recipient completes its own coin proof from a membership opening. Recipients can recognise coins paid in the same finalisation.

Across finalisations, equal nonempty roots directly link snapshots. After an append, a later opening can also reveal the peaks needed to reconstruct an earlier root. Recipients who compare their membership paths can still correlate payments when the paths contain, or let them compute, a matching subtree hash at the same position (see [Prepare sigil](#1-prepare-sigil)).

A recipient holding $\pi_{\mathsf{prep}}$ also learns the exact sigil $\xi$ and its signed anchor $\ell_t$. The sigil identifies which publication to look for in the block at $\ell_{\mathsf{pub}}$. The sender’s remaining state, including its account anchor, stays private.

> <a id="finalised-account-coin-proof"></a>
>
> **Case 4a: Account coin**
>
> **Private witness**
>
> | Field | Meaning |
> | --- | --- |
> | $\pi_{\mathsf{prep}}$ | Prepared-sigil proof. |
> | $\Pi_{\mathsf{pub}}$, $\ell_{\mathsf{pub}}$ | Publication proof and publication ledger root. |
> | $\pi_t$ | History proof from the exclusion endpoint to the publication root. |
> | Outgoing leaf, membership path, $i$ | Leaf $(\mathsf{coinID},\mathsf{recipient},\mathsf{value})$, its opening under $R$, and zero-based index. |
>
> **Constraints**
>
> 1. Recursively verify $\pi_{\mathsf{prep}}$, whose statement gives $\xi$, $\ell_t$, $R$ and $N$.
> 2. Execute $\mathsf{verifySigil}(\xi,\ell_t,\Pi_{\mathsf{pub}},\ell_{\mathsf{pub}},\pi_t)$.
> 3. Verify membership of the immutable outgoing leaf $(\mathsf{coinID},\mathsf{recipient},\mathsf{value})$ at zero-based index $i$ under $R$.
> 4. Check that the public identifier, recipient and value equal those in the opened leaf. The recursively certified account history enforces the identifier derivation at $\mathsf{Send}$.
> 5. Constrain $0\le i<N$.
> 6. Check that the supplied anchor equals $\ell_{\mathsf{pub}}$.
>
> Every coin accepted in this case lies in the state committed by a sigil that is the first publication of its key at or after the account anchor. These are exactly the coins that publication finalises: every leaf of the committed $\mathsf{sentCoins}$, at indices below $N$. The statement’s $R$, $N$ and anchor equal the $\mathsf{sentCoins}$ root and length and the $\mathsf{anchor}$ of the state the sender’s $\mathsf{Ratchet}$ on that sigil produces, but the proof does not depend on it.
>
> ---
>
> <a id="deposit-coin-proof"></a>
>
> **Case 4b: Deposit coin**
>
> **Private witness**
>
> | Field | Meaning |
> | --- | --- |
> | $\ell$ | Ledger root preceding the deposit block. |
> | Deposit outputs | Outputs of one L1 block, in consensus order. |
> | $i$ | Zero-based index of the deposit coin. |
> | $\ell_{\mathsf{pub}}$, $\Pi_{\mathsf{pub}}$ | Publication ledger root and deposit sigil’s publication proof. |
>
> **Constraints**
>
> 1. Compute $P_{\mathsf{dep}}(\ell)$ and $\Sigma_{\mathsf{dep}}$ from $\ell$ and the deposit outputs, as given under the [deposit account](#deposit-account).
> 2. Verify that $\Pi_{\mathsf{pub}}$ places the sigil $(P_{\mathsf{dep}}(\ell),\mathsf{cm}(\Sigma_{\mathsf{dep}}),\ell,\bot)$ in the $\mathsf{sigilRoot}$ at height $h(\ell_{\mathsf{pub}})$.
> 3. Check that $(\mathsf{coinID},\mathsf{recipient},\mathsf{value})$ is the leaf of the $i$-th deposit coin of $\Sigma_{\mathsf{dep}}$, with $0\le i<N$. Step 1 derived its identifier as $\mathsf{H}_{\mathsf{dep}}(\mathsf{txid},\mathsf{vout})$ from that deposit’s outpoint. The statement’s $R$ and $N$ are $\Sigma_{\mathsf{dep}}.\mathsf{sentCoins}$ and its length.
> 4. Constrain $0\le\mathsf{value}\le\mathsf{MAX\_MONEY}$. A Bitcoin output cannot exceed $\mathsf{MAX\_MONEY}$, which is no lower than Bitcoin’s own limit on an output’s value, so this always holds for a real deposit and no deposit is made unreceivable by it.
> 5. Check that the supplied anchor equals $\ell_{\mathsf{pub}}$.
>
> No prepared-sigil proof and no exclusion proof are involved. Nobody can sign for the deposit key, so the sigil enters a $\mathsf{sigilRoot}$ only by consensus inserting it from the L1 block. Consensus inserts one per block, under a key specific to that block’s $\ell$, so no earlier publication of the key can exist.
>
> **Soundness note.** The commitment is binding and the blinding is fixed. A list of deposit outputs other than the one consensus extracted from L1 therefore yields a different $\mathsf{cm}(\Sigma_{\mathsf{dep}})$, hence a sigil in no $\mathsf{sigilRoot}$. The proof shows that the coin is one of the deposits consensus recorded for that block, and nothing more. Whether consensus extracted L1 faithfully is the audit described under the [deposit flow](#deposit-flow).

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

The validator enforces the consensus rules and signs ledger MMR roots. Each signature covers the network identity with the root and verifies only under that identity. Light clients relying on these signatures trust it to enforce the rules, construct the accumulator correctly, and not equivocate. Under validator sequencing they also trust it to post every block it signs to the DA layer. These are safety assumptions in addition to the liveness assumption of non-censorship.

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
binds the key, state commitment, anchor, public nonce and publisher. A wallet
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
* the coin proof verifies against a ledger root its own node computed. Under a validator-signed root alone, a validator that signed a root containing an invalid sigil could have coins under it paid out in BTC; and
* the L1 block carrying the sigil, or under validator sequencing the batch containing its block, has $D$ confirmations, $D$ being the bridge’s choice. A preconfirmation or L2 confirmation does not suffice. A reorganised carrying block would let the sender publish a state without the coin and keep both the BTC and its balance.

It records a withdrawal key durably before any signer signs the payout, and every signer checks the paid set independently. A payout the L1 loses is broadcast again unchanged, never rebuilt.

Once completed, the coin proof shows that $v$ was debited in a published valid transition the sender cannot replace. The opening shows that the leaf commits to $s$.

The payout’s withdrawal key does not link to the ledger. Anyone can check from L1 alone that no key is paid twice and that bridge outflow never exceeds inflow.

Withdrawals cannot be refunded, so users trust the bridge both to hold deposits and to pay withdrawals. The acknowledgement and coin proof attribute a failure to pay, but this version defines no penalty. A BitVM bridge would verify the same claim (see [Future work](#future-work)).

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

A party verifying a signature or encrypting to an address learns its mailbox opening $(Q,b)$. The blinded ID $b$ hides the account ID, and $Q$ is visible for comparison with other openings. A signature under $Q$ is transferable evidence that the holder of the mailbox key signed. $b$ is not secret: anyone can form the mailbox $\mathsf{H}_{\mathsf{addr}}(Q',b)$ for a key $Q'$ of their own. A coin paid through such an opening still pays $b$, which only its owner can receive, but its handoff goes to the holder of $Q'$. A wallet therefore collects only from the mailboxes it issued, and credits a coin only to an address $b$ it issued.

**Mailbox access.** A wallet lists, reads or deletes the contents of its address’s mailbox at a [courier](#courier) with a request carrying the address’s mailbox opening $(Q,b)$, a time $t$ in seconds, and a BIP340 signature by $Q$ over

$$
\mathsf{H}_{\mathsf{mbox}}(\mathsf{origin}\,\|\,\mathsf{method}\,\|\,\mathsf{target}\,\|\,t),
$$

where $\mathsf{origin}$ is the courier’s origin as ASCII ([RFC 6454](https://www.rfc-editor.org/rfc/rfc6454): lowercase scheme and host, the port only if not the scheme’s default), $\mathsf{method}$ the request’s HTTP method in uppercase, $\mathsf{target}$ its path and any `?query` exactly as sent, and $t$ a `u64` big-endian; the first three are length-prefixed. The opening, $t$ and signature travel in the request’s `Authorization` header as `Mailbox` followed by a space and the lowercase hex of $Q\,\|\,b\,\|\,t\,\|\,\sigma$. The courier serves the request only if $\mathsf{H}_{\mathsf{addr}}(Q,b)$ is the mailbox the request names, the signature verifies, and $t$ is within five minutes of its own clock. It keeps no state for this: a copy replayed within the window repeats the same read, or the same deletion of the same entry, since an entry’s ID names its contents and is never reused for others, while a replayed list shows the mailbox as it then stands, so the courier encrypts every list response to $Q$ in [anonymous mode](#courier-messages). A wallet whose clock disagrees with the courier’s takes the courier’s time from the `Date` header of its responses.

$\mathsf{H}_{\mathsf{mbox}}$, $\mathsf{H}_{\mathsf{bak}}$, $\mathsf{H}_{\mathsf{req}}$ and $\mathsf{H}_{\mathsf{env}}$ are computed by wallets and couriers only, never in a circuit: each is a BIP340 tagged hash (SHA-256) under the tag `scsv/mbox`, `scsv/backup`, `scsv/request` or `scsv/envelope`. A length-prefixed field is its length in BigSize followed by its bytes.

A wallet may list many of its mailboxes in one request. Its body is $t$ followed by $Q\,\|\,b\,\|\,\sigma$ for each mailbox, where $\sigma$ is a signature by that address’s mailbox key over the same hash, formed with the request’s own method and target. The courier checks each entry as above and returns each mailbox’s listing encrypted to that address’s mailbox key; it may bound the number of mailboxes per request. Such a request shows the courier no more than separate requests from one client would, which it can already link (see [Security considerations](#security-considerations)).

A courier also holds each wallet’s encrypted backup, under a backup key derived from the wallet’s seed alone so that the mnemonic suffices to find it. Reading the backup takes the same signature, by the backup key, as reading a mailbox, the 32-byte backup key standing in the header for the opening, so only the wallet’s owner can download even its ciphertext; replacing it takes a signature by the backup key over

$$
\mathsf{H}_{\mathsf{bak}}(\mathsf{origin}\,\|\,d_{\mathsf{old}}\,\|\,d_{\mathsf{new}}),
$$

where $d_{\mathsf{new}}$ is the SHA-256 of the new backup and $d_{\mathsf{old}}$ that of the backup it replaces, or 32 zero bytes for the first upload. The courier stores the new backup only if the signature verifies and $d_{\mathsf{old}}$ matches what it holds, so nobody relaying the upload can change its contents. An upload carries no time: once a courier has let a backup expire, whoever kept the first upload and those after it can replay the chain, which restores an older backup, as a courier serving an old backup would. A wallet keeps collecting the mailbox of every address it has issued other than deposit addresses, replaced cards and settled requests included, since a contact may still pay an old card and a payer may pay a request late or twice. A card names one courier, and a wallet collects only at the couriers it uses, of which it may use several. A payer still holding a card that names a courier the wallet has left posts where nobody collects, so leaving a courier risks the payments sent there. Deposit addresses are public on L1 and nobody holds their openings, so collecting their mailboxes would only show the courier which deposits are the wallet’s; the wallet finds deposits on L1 instead (see [Deposits](#deposits)). The backup records the number $n$ of addresses the wallet has issued, and which of them are deposit addresses. A wallet restored from it collects the mailboxes of addresses $0$ to $n+1$: two beyond the backup, so that up to two cards revealed after the last upload are still found. A card revealed beyond those before the next upload is not collected after a restore, and payments to it go unnoticed.

A post carries the mailbox opening of the address it is posted to, which the courier checks, and no signature, since payers may be anonymous; a bare address found elsewhere, such as in a deposit, does not suffice to post. The courier’s reply to a post does not say whether it already held the same message, which would tell the sender whether an earlier copy had been read and deleted.

**Contact cards.** A contact card is a signed request for any amount, marked as a card by its type 9 record, on an address its owner keeps for one contact or, for the **public card**, for people it has not yet met. A wallet has one public card at a time and may move it to a fresh address, for instance after spam; cards shared before then go stale. A first message to a public card is an [introduction](#courier-messages); from then on each side gives the other a card of its own for that relationship, so that a card passed on does not identify the wallet’s other cards. Contacts who both hold the public card, or whom the wallet has both paid (see [Security considerations](#security-considerations)), can still link it, as can a courier unusual enough to identify the wallet. A wallet names a sender only by the card of the contact whose key authenticated the message. It takes only a marked request as a card: an any-amount request with no memo names nothing more, and its owner reads no introductions posted to it.

<a id="courier-messages"></a>

#### Courier messages

Everything a wallet sends through a courier is a **courier message**: an introduction, a coin handoff (which may carry a **note** from its payer, at most 2048 bytes and opaque to the wallet, which the payee keeps with the coin: what a service paid this way needs to know about the payment; where the payee's request carries its account identity, the coin's recipient may instead be derived from the note, as $\mathsf{H}_{\mathsf{bid}}(\mathsf{id},r)$ with $r$ a domain-separated hash of the exact note bytes, which the payee opens with those bytes), a payment request, the cancellation or decline of a request, a contact update, or a rotation acknowledgement. Each message is encrypted with HPKE ([RFC 9180](https://www.rfc-editor.org/rfc/rfc9180)) to the mailbox key $Q_R$ of the recipient’s address $b_R$, and posted to that address’s mailbox $\mathsf{mailbox}_R=\mathsf{H}_{\mathsf{addr}}(Q_R,b_R)$ as

$$
\mathsf{enc}\,\|\,\mathsf{ct},
$$

the HPKE encapsulated key and ciphertext of a single-shot seal. The message’s kind, sender and contents are inside $\mathsf{ct}$; the courier sees only its size, which can reveal its kind. The cipher suite is the one Bitcoin applications already use, for instance BIP 77’s asynchronous Payjoin, and that the `bitcoin-hpke` library implements:

* KEM: DHKEM(secp256k1, HKDF-SHA256), as specified in [draft-wahby-cfrg-hpke-kem-secp256k1](https://datatracker.ietf.org/doc/draft-wahby-cfrg-hpke-kem-secp256k1/); KDF: HKDF-SHA256; AEAD: ChaCha20-Poly1305.
* An x-only key such as $Q_R$ or $Q_S$ stands for the point with even $y$, as in BIP340, and its secret is negated where needed to match.
* $\mathsf{info}=\mathsf{H}_{\mathsf{env}}(\mathsf{hrp}\,\|\,\mathsf{version}\,\|\,\mathsf{purpose}\,\|\,\mathsf{mailbox}_R)$, where $\mathsf{hrp}$ is the network’s request prefix, length-prefixed, $\mathsf{version}$ the byte `0` for this specification, and $\mathsf{purpose}$ the byte `0` for a courier message, `1` for a courier’s list response, or `2` for handoff attribution; the associated data is empty. HPKE itself binds the mode, $\mathsf{enc}$, and the recipient’s and, in authenticated mode, the sender’s public keys.

The suite is not key-committing, and need not be: a recipient opens a mailbox’s messages only under that address’s mailbox key and, as senders, the card keys of the one contact the mailbox is kept for (see below).

There are two modes:

* **Base mode** seals introductions (which carry their own authentication, below), coin handoffs and courier list responses to the recipient. Only the recipient can decrypt the envelope, which names no sender.
* **Authenticated mode** seals contact control messages and the optional attribution inside a coin handoff. The sender uses its current card for contact control messages, its public card for accepting an introduction, or the card being replaced for announcing a rotation. For handoff attribution it uses the last card the peer acknowledged, so a payment can be attributed even if it arrives before the rotation update. The recipient opens control messages only on a mailbox kept for that contact, under its current card key, with the exact-rotation replay exception below. The recipient may verify handoff attribution under the contact’s current and earlier card keys. It tries no contact key on a mailbox kept for someone else. HPKE authentication provides no transferable evidence of the sender, though signed requests and cards inside an envelope remain verifiable independently.

The outer envelope does not carry its mode. A wallet first tries base mode, then checks contact authentication only where the mailbox has a contact assignment. The courier can infer relationships from mailbox use, message sizes and network origins.

Leaking a sender’s key reveals none of the messages it sent, since the ephemeral key behind each $\mathsf{enc}$ is discarded. A card key is also the key its owner receives under, so its leak reveals what the contact sent to that card, and lets its holder forge messages to that card and move the relationship to a card of its own with a contact update; the owner then has to introduce itself again. Every key derives from the seed, so a leaked seed reveals every message the wallet received.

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

* **Introduction:** to a public card, sealed in base mode: the sender’s card for the recipient, optionally a signed request it asks the recipient to pay, and an attribution: a separate authenticated HPKE seal with purpose `2`, under the key of the card the introduction carries, whose plaintext is the protocol byte-string hash of the wire-encoded card and request. The recipient accepts an introduction only if the attribution opens under that card’s key, so a request is provably from whoever holds the card it carries and nobody can attach a request to another’s card; this shows possession of the card’s key, not who the holder is. The wire encoding of `Introduction` is the card text, an optional request text and the attribution bytes. The courier sees only the envelope. A sender can thus ask someone who has not accepted it, with the request inside its introduction; adding a contact alone sends nothing. Until the recipient accepts, the request is one from that card’s holder and not from a contact; accepting makes it a request from the new contact. The recipient’s user decides whether to add the contact, and accepts with a contact update to the card the introduction carried, authenticated under the public card the introduction was sent to and carrying the card the wallet now keeps for the introducer. The introducer applies it as that contact’s first update.
* **Carded handoff:** a coin handoff from a payer that chooses to share a card (off by default, and only to a payee that is no contact): the handoff, the payer’s card for the payee, and an attribution as for an introduction, a separate authenticated HPKE seal with purpose `2` under the key of that card whose plaintext is the protocol byte-string hash of the pair (hash of the wire-encoded handoff, card text). The recipient credits the coin as for any handoff, and keeps the card only if the attribution opens under that card’s key, so a card is never attached by someone who does not hold its key; this shows possession of the card’s key, not identity. The card’s address takes introductions like a public card, so the payee can add the payer as a contact and ask it for a payment.
* **Coin handoff:** the coin, membership evidence, $\pi_{\mathsf{prep}}$ and receipt, or the completed coin proof, posted to the mailbox of the address the coin pays. The outer handoff is sealed in base mode. When the payer opts in to attribution, it includes a separate authenticated HPKE seal with purpose `2` whose plaintext is the protocol byte-string hash of the wire-encoded handoff. The recipient can credit the handoff using the receiving mailbox key and the ordinary coin checks, even without a matching contact assignment after restore. Successful verification of the inner seal adds attribution.
* **Request:** a signed [payment request](#invoices-and-payment-requests), authenticated, from one contact to another.
* **Request cancellation:** names the request hash of a request its sender sent earlier, which the recipient then no longer offers to pay. A wallet keeps the request hashes of requests it has paid, dismissed or seen cancelled, and ignores a request that arrives again, such as a copy the courier posts twice; a payee that wants paying again sends a new request, with a new nonce.
* **Request decline:** names the request hash of a request the recipient sent the sender, which the sender dismissed; the requester shows it as declined, never paid. A requester accepts it only for a request it sent that contact, and a request already paid or cancelled stays so.
* **Contact update:** the sender’s card for the recipient, including its courier if it names one, authenticated under the sender’s current card, and the time it was sent, in seconds, later than that of any update the sender sent that recipient before. An update that only changes the courier keeps the card; the sender moves to a card on a fresh address only when its user asks, for instance after a key leak. The recipient applies an update whose time is later than that of the last one it applied, and one carrying a new card makes that card current. Older updates and exact replays do not change the card. A card naming no courier tells the recipient to pay the sender by handing the coin over directly and to send it no courier messages, until a later update names a courier; the sender still receives the recipient’s messages, at the courier of the recipient’s card. Its user sees the change in the activity and may also edit a contact by hand. The wallet keeps earlier card keys for handoff attribution and keeps collecting its earlier card mailboxes. A restored wallet sends each contact a fresh update. If its backup predates an acknowledged rotation, the contact may already require a key the restored wallet no longer associates with that relationship. A fresh introduction can establish a new relationship.
* **Card rotation acknowledgement:** after durably applying a new card for an established contact, the recipient sends the new card's mailbox $\mathsf{H}_{\mathsf{addr}}(Q,b)$, not its address $b$, and the update time to the new mailbox in authenticated mode. The rotating wallet saves the new mailbox and exact update before sending. It retries until it records a matching acknowledgement, or receives a payment request, cancellation or decline authenticated by the peer at the new mailbox. The wallet keeps polling the previously advertised and pending routes during the exchange. It can advertise a replacement courier while waiting for confirmation. A repeated update under the previous card key can elicit another acknowledgement at the current courier only if it matches the last applied rotation exactly. Both peers need a courier for the exchange.

#### Deposits

A deposit is credited by whoever owns the address in its $\mathsf{OP\_RETURN}$, so a wallet is involved on the receiving side even when the depositor is a plain L1 wallet. A deposit output with a malformed $\mathsf{OP\_RETURN}$, or naming an address nobody owns, is unrecoverable. A wallet that is itself the depositor constructs the deposit transaction rather than handing the user a bridge address to pay.

A deposit is public on L1, as in any transparent-to-shielded transfer. The receiving wallet therefore hands out a fresh diversified address for every expected deposit and never reuses it in an ordinary invoice. It discovers deposits by watching L1 for $\mathsf{BRIDGE\_SCRIPT}$ outputs naming its addresses, scans for them on recovery from seed, and builds the deposit coin proof itself.

#### Withdrawals

A paid withdrawal is public on L1. The wallet uses a fresh salt and a script it will not reuse. Before $\mathsf{Send}$, it checks the bridge’s conditions on $s$ and $v$ (see [Bridge](#bridge)); a coin that violates them is spent but unpayable. The wallet retains the opening with the leaf because it cannot derive it from the seed.

Once it has the receipt, the wallet sends the claim to the bridge and verifies the acknowledgement under its pinned bridge key. It reports the withdrawal as acknowledged while it holds a valid acknowledgement, and as paid once an L1 transaction carrying the withdrawal key pays $s$.

#### Signing and retries

The client anchors each sigil at the root $\ell_t$ its exclusion proof ends at. Consensus accepts it only in a block $n$ with $1\le n-t\le A\le B$, so a published sigil always satisfies the bound $\mathsf{verifySigil}$ checks, and $\pi_{\mathsf{prep}}$ never needs fresher evidence.

A publication key has at most one live sigil. The client may retransmit identical signed bytes, but must not change the commitment or anchor while the earlier sigil remains admissible. Before replacing a candidate, it establishes that:

* the old anchor is inadmissible for the next publication block; and
* the key has not appeared from the account anchor through the current authenticated tip.

It then signs the current state, proves $\mathsf{PrepareSigil}$ for the replacement, and gives the new $\pi_{\mathsf{prep}}$ to every recipient whose coin the old sigil would have finalised.

An unsuccessful publication executes no account transition; a published candidate is applied to its exact committed state (see [$\mathsf{Ratchet}$](#4-ratchet)). Historical exclusion, not this policy, prevents a later publication under the same key from being accepted as another valid finalisation.

#### Confirmations

The wallet accepts a receipt only if it verifies under the receipt key it pins and over its exact live sigil. It keeps the receipt with that sigil and reports the payment as preconfirmed only while it holds one. A sigil found already in the ledger, after a submission whose answer was lost, has no receipt and is not reported as preconfirmed. It reports the payment as L2-confirmed once a publication proof for its sigil verifies under an authenticated ledger root.

A receiving wallet verifies the prepared-sigil proof, the coin’s membership at an index below the exposed accumulator length, and the receipt over the prepared sigil under its pinned receipt key. It authenticates the prepared sigil’s exclusion endpoint $\ell_t$, which is the sigil’s anchor, as a ledger root of its own network (see [Root authentication](#root-authentication)). One receipt key may serve several networks, so the receipt’s signature alone does not say which network the promise was made on, and the prepared-sigil proof does not authenticate its endpoint: only the authenticated root shows that the promise was made on the recipient’s network. It checks that the coin pays an address the wallet issued, the one whose mailbox it arrived on if it came through a courier, and that the coin has not already been received. It runs the cheap checks first, so that junk posted to its mailboxes costs little to refuse: it opens the envelope, verifies the receipt, checks the recipient and that the coin is new, then checks the membership opening, and verifies $\pi_{\mathsf{prep}}$ last. It caches the $R$ and $N$ of a verified $\pi_{\mathsf{prep}}$ by its sigil, so a later handoff on that sigil needs no proof work: it checks that handoff’s membership under the cached $R$ and $N$, and refuses one that names others, and remembers a proof that failed by its hash, so an identical copy is refused at once; it may bound that set, forgetting the oldest. A handoff carrying a completed coin proof has no receipt: the wallet checks its recipient, that the coin is new, and that its publication root is authenticated before verifying it. It never rejects a sigil for one failed proof: anyone holding that sigil’s receipt, such as another of its recipients, could otherwise attach it to junk and block the genuine handoff. It reports the incoming payment as preconfirmed while it holds one, and as received once $\mathsf{Receive}$ credits the coin.

### Security considerations

Clients verify every proof they accept; proof-serving services are not trusted for correctness. The protocol still relies on three parties:

* **[Validator](#validator).** Light clients trust it to enforce the consensus rules and build the accumulator behind the roots it signs, and never to sign two roots at one height. Under validator sequencing they also trust it to post every block it signs to the DA layer. Full nodes reject an invalid sigil and recompute every deposit sigil from L1. Two signed roots at one height are transferable evidence of equivocation. A withheld block shows only as its absence from L1 (see the trust note under [L2 blocks and sequencing](#l2-blocks-and-sequencing)). No penalty in this version.
* **Admitting party** (see [Preconfirmations](#preconfirmations)). Trusted to publish each receipted sigil before its anchor expires. For anchor height $a$, the deadline is $a+A$. A receipt, an authenticated root at that height, and an exclusion proof covering $(a,a+A]$ demonstrate a broken promise. A proof of a different sigil published under the same nullifier in that interval also suffices. This version defines no penalty.
* **[Bridge](#bridge).** Trusted with custody of the deposited BTC and to pay every withdrawal it acknowledged. The acknowledgement and the coin proof show an unpaid claim, and L1 alone shows a withdrawal key paid twice or outflow exceeding inflow. No penalty in this version; the multisig limits what one signer can do.

A signed root authenticates the validator’s history; full nodes check its consensus validity, while light clients trust the validator (see [Root authentication](#root-authentication)). A receipt promises inclusion but does not authorise an account transition. Recipients verify self-contained coin proofs and need no further sender participation after the handoff.

On privacy, the DA layer shows each sigil’s publication key, commitment and anchor and nothing of the state. A recipient learns what its coin proof exposes: the sender’s sent-coin accumulator root $R$, its length $N$ and the publication root, and the membership path of its own leaf. Recipients can compare $R$, $N$ and the root to recognise coins proved under the same finalisation. Across finalisations, equal nonempty roots link the payments directly. After an append, an opening can reveal an earlier root or a subtree shared with another opening. Once linked and ordered, the difference in $N$ gives the number of coins appended between the finalisations (see [Prepare sigil](#1-prepare-sigil)). The rest of the sender’s state, including its account anchor, stays private. Deposits and withdrawals are public on L1, so the wallet never reuses a deposit address or a withdrawal script (see [Wallet](#wallet)).

The bridge learns the coin proof’s public fields; the payout reveals $s$ and $v$. The commitment $w$ is never opened on the ledger, so it provides no public link between the coin and payout.

A [courier](#courier) cannot read courier messages, but sees every mailbox’s address and opening, the size and time of every post, read and delete, and every client’s network origin. A wallet collects all its addresses from its courier and keeps its backup there under one key, so the courier can link the wallet’s addresses, including the cards it keeps for each contact, and the wallets that post to them. An operator that also runs the publisher or a vRPC can tie a payment’s sigil to both its parties. Hiding this needs network-level anonymity, which this version does not provide. A payee can associate an anonymous handoff with an authenticated sender when it can link that payment to an attributed handoff. Across finalisations, that association depends on the available accumulator evidence.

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
* Deposits and forced inclusion under validator sequencing. Both need each L2 block to name the L1 height it was built against: an *L1 origin*, never decreasing and below the block’s L1 confirmation height. Advancing it is an obligation. The block that advances it past an L1 block must take in that block’s deposits and any sigils posted directly to it, in L1 order. Consensus also bounds how far the origin may trail L1. This also needs a rule that stops the validator from letting a forced sigil’s anchor go stale by producing L2 blocks faster than it advances the origin.

* Multisig via FROST.
* Forward secrecy for recipients of courier messages, which needs interactive key ratchets.
* Padding courier messages so that their sizes do not reveal their kinds.
* Network-level anonymity towards couriers, so that a courier cannot link the addresses one client collects or posts to.
* Limiting spam to mailboxes, which accept posts from anyone. A sender holding one genuine receipt can still make a wallet verify a proof for each distinct junk handoff.
* Proving ownership of an address in zero knowledge instead of revealing its mailbox opening.
* Wallets on several devices, whose contact updates could fork.
