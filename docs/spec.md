# Shielded CSV protocol specification

*Authored by: https://ideal.group/*
*Last revised: 17 Dec 2026*

Shielded CSV is a private payments protocol designed for high throughput and low latency. Accounts keep their state and validity proofs off-chain and exchange coins directly. Each account finalises its state by publishing a short commitment on-chain, preventing it from finalising conflicting histories.

BTC enters through L1 deposits, which consensus finalises as outgoing coins of a public deposit account. BTC leaves through withdrawals: coins addressed to commitments to L1 output scripts. The bridge holds the deposited BTC and pays those scripts once the coins are finalised.

This document specifies a minimum viable Shielded CSV metaprotocol on Bitcoin. It treats cryptographic primitives, including zk-SNARKs, as black boxes.

See the [Ratchet vectors](spec/ratchet-vectors.json), [validator and receipt vectors](spec/validator-vectors.json) and [vector guide](spec/vectors.md) for reproducible examples.

Read the [Overview](#overview) for the concepts and payment flows, then the [Specification](#specification) for the data structures and ledger rules. The [Relations](#relations) define the proof constraints; both Specification and Relations are normative. [Operation](#operation) explains how nodes and wallets use them, including trust assumptions, and [Future work](#future-work) lists unresolved extensions.

## Overview

Begin with [accounts and coins](#accounts-and-coins) to understand private state and value transfers, then [sigils and finalisation](#sigils-and-finalisation) to see how that state is committed on-chain. The [payment](#payment-flow) and [deposit](#deposit-flow) flows put these concepts together. Use the [notation guide](#notation-guide) as a reference for the formal sections.

### Accounts and coins

An account’s state is private to its owner. It holds a balance, the coins received, the coins sent since its last finalisation, a record of its finalisations, and an **account proof** that every transition producing it was valid. Transitions happen off-chain. $\mathsf{Send}$ debits the balance and appends outgoing **coins**, values addressed to recipients. $\mathsf{Receive}$ credits a coin once it is shown to lie in a sender state that has been finalised. The account proof stays with its owner and is extended at each transition. What a sender hands over is a **prepare proof**, which states one digest about the sender’s state, so a recipient verifies one proof rather than the sender’s history.

The consensus ledger orders signed publications. The account relations use this order and the account’s MAC key to select a single finalisation at each key rotation. An account may perform multiple off-chain transitions between finalisations. It finalises the resulting state by publishing a **sigil** that nullifies its previously finalised state and commits to the new one.

### Sigils and finalisation

An outgoing coin becomes receivable when a sigil committing to it lands as the first entry with a valid account MAC after that account’s last finalisation or Genesis. Consensus can record several entries under one publication key. The account proves which earlier entries have invalid MACs and advances its keys once it has a landing for its own sigil.

The sigil for the account’s $i$-th finalisation commits to the resulting state:

$$
\xi_i=(P_i,\mathsf{core}(\Sigma_i),\mathsf{anchor}_i,\mathsf{sig}_i,t_i).
$$

Here, $P_i$ nullifies the previous committed account state, and $\mathsf{core}(\Sigma_i)$ commits to its identity, key slots, coin state and finalisations. The tag $t_i$ authenticates the sigil under the account’s MAC key.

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

The diagram shows two successive finalisations, their committed states and sigils, and the ratchets that follow. $\mathsf{Ratchet}$ sets the anchor to the root $\ell_i$ the sigil was published in. Between finalisations, $\mathsf{Exclude}$ moves it forward, to $\ell_i'$, over blocks where the current key is absent or whose entries it has disproved. The diagram shows an uncontested publication. The wallet initially signs at its current account anchor.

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
\node[sigil, c1] (X1) at (0, 6.4) {$\xi_1=(P_1,\mathsf{core}(\Sigma_1),\mathsf{anchor}_1,\mathsf{sig}_1,t_1)$};
\node[lbl, above=2pt of X1] {accepted in the block with ledger root $\ell_1$};
\node[sigil, c2] (X2) at (11.4, 6.4) {$\xi_2=(P_2,\mathsf{core}(\Sigma_2),\mathsf{anchor}_2,\mathsf{sig}_2,t_2)$};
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

Borrowing from the [Tachyon](https://tachyon.z.cash/) design, consensus prunes historical sigil data. The window suppresses repeats of a sigil’s digest and tag. Clients obtain authenticated landing and exclusion evidence from a verifiable RPC (vRPC) or, where historical data are needed, an archive.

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

The validator posts consecutive L2 blocks in a **batch**. Its DA encoding is

```text
first_ordinal_le64 ‖ aggregate_response[32]
  ‖ (body_len_le32 ‖ anchor_groups ‖ ledger_root[32] ‖ service_signature[1637])+
```

Each block’s body is the canonical [anchor groups](#sigil-bundle). Its ordinal is the first ordinal plus its zero-based position in the batch. The validator’s [leanXMSS service key](#leanxmss-signatures) signs each block over

```text
body_digest = H(0x2e ‖ anchor_groups)
block_message = H(0x13 ‖ network ‖ ordinal_le64 ‖ body_digest ‖ ledger_root)
```

Here the ledger root is the bound root after the block. The [network identity](#parameters) pins the service ID as publisher and sequencer. Full nodes can verify a carried block’s service signature before they have its preceding blocks. They check the batch’s single BIP 458 account-signature aggregate over blocks in ordinal order and sigils in publication order, using the verifier’s history to resolve the account signatures’ anchor counts. Applying a block verifies that it produces the signed root. The L2 body carries the account signature nonces. The batch-wide aggregate response is computed when signed blocks are assembled for posting. The block signature binds the body, ordinal and root independently of how the blocks are batched. A block does not bind an L1 origin. Deposits beyond the configured genesis deposit and forced inclusion under validator sequencing require one.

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
5. The recipient verifies the handoff and receipt, checking that the coin is addressed to it and that the sigil’s anchor is a ledger root of its own network (see the wallet’s [confirmation checks](#wallet-confirmations)). The incoming payment is now preconfirmed.
6. Once the sigil is published, anyone with the handoff data can request its [landing](#2-publication-proofs) from the ledger service.
7. The recipient checks that the prepare proof and landing establish finalisation, then credits the coin using $\mathsf{Receive}$.
8. The sender applies $\mathsf{Ratchet}$ before publishing its next sigil.

The recipient can complete an uncontested payment from the initial handoff and its landing while the sender is offline. If earlier validly signed entries with invalid MACs obstruct that landing, the sender proves through them with [Disprove](#disprove) and [Exclude](#2-exclude) and hands over a refreshed prepare proof for the same sigil. A different entry with a valid MAC ahead of the sender’s entry prevents that sender copy from finalising. The sender’s $\mathsf{Ratchet}$ advances its own account. A recipient verifies a prepare proof and hash paths to credit the coin.

Once the sender has ratcheted, it can deliver any coin it sent again, however long ago, with a prepare proof with $f=\mathsf{true}$ over the finalisation that holds it, read from its account. That coin needs no publication proof, since the sender’s $\mathsf{Ratchet}$ already checked the publication (see [Prepare](#1-prepare)).

> **Note — Publisher fees.** Publisher fees will use this property. A fee is an outgoing coin to the publisher in the committed state. The publisher checks its coin using $\pi_{\mathsf{prep}}$ and the sigil’s publication proof. Fees are not otherwise specified in this version.

If $\xi$ expires unpublished, the sender can prove its expiry and non-inclusion, then replace it with a sigil that includes the same coins (see [Signing and retries](#signing-and-retries)). The sender hands each recipient the new $\pi_{\mathsf{prep}}$.

### Confirmations

A payment passes through three kinds of confirmation, each a statement about the sigil that finalises it:

1. **Preconfirmation.** The admitting party has promised that consensus will accept the sigil (see [Preconfirmations](#preconfirmations)).
2. **L2 confirmation.** The prepare proof and landing establish finalisation in a ledger covered by an authenticated root. Under validator sequencing, this precedes the first L1 confirmation; under L1 sequencing, this follows it, because the validator signs only after the carrying L1 block exists.
3. **L1 confirmations.** The sigil has $k$ L1 confirmations when the DA transaction carrying it has $k$ confirmations on Bitcoin.

Light clients treat L2 confirmation as final under the [validator trust assumptions](#validator). Receiving a coin does not require the sender to ratchet its account.

#### Preconfirmations

A sigil is **preconfirmed** when the **admitting party** returns a signed [receipt](#receipt) promising that consensus will accept it. This party is the publisher under L1 sequencing and the validator under validator sequencing. Wallets pin its **receipt key**.

1. The sender signs its sigil, records it as its account’s single live sigil, and submits it to the publisher. Under validator sequencing, the publisher forwards it to the validator.
2. The admitting party checks the sigil’s signature, anchor and admission limits. It may admit several distinct digest and tag pairs under one nullifier. The admitting party durably records the sigil and signs a receipt, which the publisher returns to the sender. The sender may replace a sigil under the same key after proving both anchor expiry and non-inclusion (see [Signing and retries](#signing-and-retries)).
3. The sender verifies the receipt for its live candidate under the pinned receipt key, then stores it. The payment is now preconfirmed. Recipients receive the same assurance through the [payment handoff](#payment-flow).
4. The sigil is posted to the DA layer in a bundle or L2 block. If publication is lost, the responsible [publisher](#publisher) or [validator](#validator) resubmits the same bytes.

A receipt does not establish publication. The wallet freezes changes to the core while the candidate is live. Exclude and Disprove may advance its exclusion evidence during this period.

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
issuance. Mock uses stub recursive proofs. Deployments using MORPS check its proof statements under their configured family key. The implementation is unaudited and suitable only for test funds.

### Notation guide

The formal definitions below use the following notation. Ledger heights count L2 blocks unless explicitly labelled L1.

| Symbol or term | Meaning |
| --- | --- |
| $\sigma$, $\sigma'$ | Input and output account states of a transition |
| $\Sigma$ | The account state committed by a sigil |
| $\xi$ | A sigil with a publication key, account core, anchor count, signature and MAC tag |
| $d$ or $\xi_d$, $t$ | The digest binding the nullifier, core and sigil anchor, and its 16-byte MAC tag |
| $\mathsf{cm}(\Sigma)$, $\mathsf{core}(\Sigma)$ | The complete state commitment and the part of it a sigil commits to |
| $\ell$; $h(\ell)$ | A ledger, the pair $(\ell.\mathsf{root},\ell.N)$ of its history tree’s root and leaf count; the height of its newest leaf, $\ell.N-1$ |
| Account anchor, $\Sigma.\mathsf{anchor}$ | Ledger through which the account has excluded entries under its current nullifier since its last finalisation or Genesis |
| Sigil anchor, $a$ | The history at the count $\xi.\mathsf{anchor}$. Consensus may accept the sigil only in the next $A$ blocks after $a$. |
| Publication root, $\ell_{\mathsf{pub}}$ | Ledger whose newest block contains the sigil; also the time of the coins it finalises |
| $\pi_{\mathsf{prep}}$; $f$ | Prepare proof; its bit: $\mathsf{false}$ for a prepared sigil, $\mathsf{true}$ for a finalisation the account recorded |
| $\Pi_{\mathsf{pub}}$, tiles | A block’s sigil inclusion proof, and window proofs that show a nullifier absent or present at a given list head |
| $\pi_{\mathsf{hist}}$ | Prefix proof: one ledger’s history is a prefix of another’s |
| $R$, $N$; $i$ | Pending tree root and count; a zero-based coin index |
| $A$; $B$ | Maximum sigil-anchor age and window for nullifier lists and repeat suppression, in L2 blocks; $A\le B$ |
| L1 confirmation height | Height of the Bitcoin block carrying a sigil or L2 batch; distinct from the ledger’s L2 height |

## Specification

The specification first defines the [data structures](#data-structures) used in payments, then the [ledger](#ledger) that records their finalisation. Read these definitions before the proof relations; return to the field descriptions and parameters as needed.

### Data structures

The definitions begin with the [hashes](#hashes) every structure is built from, then the [account](#account) and its [ID](#id), [addresses](#address) and [coins](#coin). These describe the private state and the value an account sends or receives. The [withdrawal commitment](#withdrawal-commitment) addresses a coin to an L1 payout script. The [sigil](#sigil), its [signature](#signature) and the [sigil bundle](#sigil-bundle) describe what is published.

The [deposit coin](#deposit-coin), [deposit account](#deposit-account) and [deposit sigil](#deposit-sigil) show how L1 deposits fit the same model. [Invoices and payment requests](#invoices-and-payment-requests) define what a recipient gives a payer, and [integer bounds](#integer-bounds) apply throughout the protocol.

#### Hashes

Protocol records, tree nodes and tagged protocol strings use SHA3-256 in the MORPS proof system’s fresh-sponge format ([MORPS](morps.md#2-hash)), under a tag whose type says its family. A 136-byte rate block holds 128 payload bytes and an 8-byte side channel, which no payload byte reaches. Block 0’s side channel is the family’s byte, a payload under 128 bytes is zero-filled to 128, every later block’s side channel is zero, and the last block closes with FIPS 202’s padding. A digest is therefore stock SHA3-256 of those bytes, and a payload of $n$ bytes costs $\max(1,\lceil n/128\rceil)$ permutations.

* **Proven** hashes, side-channel byte $0x14$, are those a proof opens. Each is exactly one 128-byte block. A **record** $\mathsf{H}_K(x)$ lays its fields $x$ out from byte 0, zeros after them, and the kind word $\texttt{"SCSV"}\,\|\,0^3\,\|\,K$ at bytes 120–127. A **tree node** is the payload of its four 32-byte children in order, with no kind word.
* **Unproven** hashes, side-channel byte $0x17$, are every digest no proof opens: seed derivations, signing messages, receipts, mailboxes, identifiers and withdrawal commitments. Their payload is $\mathsf{len}(d)_{\mathrm{le64}}\,\|\,d$, and a protocol string’s $d$ opens with its own one-byte tag from the [tag registry](protocol.md#hashing). $\mathsf{H}$ with a leading tag byte, as in $\mathsf{H}(0x22\,\|\,\dots)$, denotes this hash.

The side-channel byte keeps the families apart, so the same 128 payload bytes hash differently as a record and as a string. Integers are little-endian unless a field says otherwise. The proven records are:

| Kind $K$ | Record | Fields, by byte offset |
| --- | --- | --- |
| $0x01$ | $\mathsf{H}_{\mathsf{LEDGER}}$, a signed ledger root | root 0–31, $N$ 32–39 |
| $0x02$ | $\mathsf{H}_{\mathsf{BLOCK}}$, a ledger leaf | window root 0–31, sigil root 32–63, height 64–71 |
| $0x03$ | $\mathsf{H}_{\mathsf{SIGIL}}$, the deposit sigil's sigil-tree leaf | $\xi_d$ 0–31, zero 32–63, zero 64–95 |
| $0x04$ | $\mathsf{H}_{\mathsf{GAP}}$, a gap leaf | key 0–31, next 32–63, list head 64–95 |
| $0x05$ | $\mathsf{H}_{\mathsf{ACCOUNT}}$, the account commitment | core 0–31, excluded point digest 32–63, ledger state root 64–95, ledger state count 96–103, mode 104 |
| $0x06$ | $\mathsf{H}_{\mathsf{KEYS}}$ | ID 0–31, current slot digest 32–63, next slot digest 64–95 |
| $0x08$ | $\mathsf{H}_{\mathsf{ID}}$, an account ID | ledger root 0–31, $\mathsf{nf}_0$ 32–63, first MAC key commitment $C_0$ 64–95, ledger count 96–103 |
| $0x09$ | $\mathsf{H}_{\mathsf{ADDRESS}}$, an address | $\mathsf{id}$ 0–31, blind 32–63 |
| $0x0A$ | $\mathsf{H}_{\mathsf{OUT\_COIN}}$, an outgoing leaf | seed 0–31, recipient 32–63, value 64–71 |
| $0x0E$ | $\mathsf{H}_{\mathsf{COINS}}$ | received root 0–31, pending root 32–63, balance 64–71, received count 72–79, pending count 80–87 |
| $0x11$ | $\mathsf{H}_{\mathsf{SEND}}$, a coin ID | seed 0–31 |
| $0x12$ | $\mathsf{H}_{\mathsf{DEP}}$, a deposit coin's ID | seed 0–31 |
| $0x13$ | $\mathsf{H}_{\mathsf{XI}}$, a sigil digest $\xi_d$ | $\mathsf{nf}$ 0–31, core 32–63, anchor root 64–95, anchor count 96–103 |
| $0x14$ | $\mathsf{H}_{\mathsf{PREP}}$, a prepared sigil | authorisation 0–31, $R$ 32–63, $N$ 64–71, excluded point digest 72–103, form 104 |
| $0x16$ | $\mathsf{H}_{\mathsf{DEP\_NF}}$, a deposit account's nullifier | ledger root 0–31, ledger count 32–39 |
| $0x17$ | $\mathsf{H}_{\mathsf{FIN}}$, a finalisation | $R$ 0–31, $\ell_{\mathsf{pub}}$ root 32–63, $N$ 64–71, $\ell_{\mathsf{pub}}$ count 72–79 |
| $0x40$ | $\mathsf{H}_{\mathsf{KEYCOMMIT}}$ | MAC key $K$ 0–31 |
| $0x41$ | $\mathsf{H}_{\mathsf{KEYSLOT}}$ | nullifier digest 0–31, MAC key commitment $C$ 32–63 |
| $0x42$ | $\mathsf{H}_{\mathsf{TAG}}$ | sigil digest $d$ 0–31, MAC key $K$ 32–63 |
| $0x43$ | $\mathsf{H}_{\mathsf{AUTH}}$ | sigil digest $d$ 0–31, tag $t$ 32–47 |
| $0x45$ | $\mathsf{H}_{\mathsf{OCC}}$, a link in the nullifier’s list | previous head 0–31, block segment 32–63, block ordinal 64–71 |
| $0x46$ | $\mathsf{H}_{\mathsf{PUBL}}$, a published sigil's sigil-tree leaf | authorisation 0–31, publisher 32–63, list head 64–95 |
| $0x47$ | $\mathsf{H}_{\mathsf{ENT}}$, a segment entry | sigil digest $d$ 0–31, tag $t$ 32–47, rest 48–79 |
| $0x48$ | $\mathsf{H}_{\mathsf{CORE}}$, the account core | keys 0–31, coins 32–63, finalisations root 64–95, finalisations count 96–103, blind 104–119 |
| $0x49$ | $\mathsf{H}_{\mathsf{EXCL}}$, the excluded point | head $q$ 0–31, account anchor root 32–63, anchor count 64–71, segment $x$ 72–103 |

These byte values and layouts are consensus format. Proven record kind `0x07` is retired.

#### Trees

Every tree is a fixed-depth 4-ary Merkle tree. A tree of depth $D$ has $4^D$ leaf positions, filled densely from index 0; leaf $i$ sits under digit $(i\gg 2k)\mathbin{\&}3$ at level $k+1$, least significant first. A node is the tree-node hash of its four children. An empty position at level $k$ is $Z_k$, with $Z_0=0^{32}$ and $Z_{k+1}$ the node of four $Z_k$. A path to a position is its index and three siblings at each level.

* An **append tree** binds its count: it is named by the pair $(\mathsf{root},N)$ of its root and leaf count, and holds at most $4^D$ leaves. Appending needs its **frontier**, the path of position $N$, which exists while $N<4^D$; a full tree takes no append, and its frontier is its root, which is part of the state that holds the tree and is committed through its root. A **prefix proof** shows the tree of $N_1$ leaves a prefix of the tree of $N_2\ge N_1$: the paths of position $N_1$ in both, which agree left of the path and the older of which is empty right of it. A tree is a prefix of itself. The ledger’s history, an account’s pending tree and its finalisations are append trees.
* An **indexed tree** holds a set of 32-byte keys, ordered as byte strings, with sentinels $0^{32}$ and $1^{256}$. Its leaves are **gap leaves** $\mathsf{H}_{\mathsf{GAP}}(k\,\|\,k^+\,\|\,\mathsf{head})$ in arrival order: leaf 0 is the sentinel gap $(0^{32},1^{256})$, and inserting $x$ rewrites the gap $(k,k^+)$ holding it to $(k,x)$ and appends $(x,k^+)$ at the next free index $n$. Absence of $x$ is one leaf with $k<x<k^+$. An insert is proven from the root by that leaf and the path of position $n$. It holds at most $4^D-2$ keys. The window uses the list head for each key. The received set and sentinel gap use a zero head.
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

The private account holds an identity, a balance, coin trees and its key schedule. A key slot pairs an ephemeral BIP340 publication key with a secret MAC key $K$. The state holds $\mathsf{nf}=\mathsf{H}(0x29\|P)$, where $P$ is the x-only public key, and $C=\mathsf{H}_{\mathsf{KEYCOMMIT}}(K)$. The slot digest is $\mathsf{H}_{\mathsf{KEYSLOT}}(\mathsf{nf}\|C)$. The current slot is open as $(\mathsf{nf}_{\mathsf{cur}},C_{\mathsf{cur}})$ and the next slot is committed by its digest. After Ratchet, the next slot becomes the current slot. Keys must be unpredictable and unique to one rotation index of one account.

The state’s ledger state $\lambda$ is its latest incorporated ledger. Its **excluded point** $(q,\alpha,x)$ holds a list head $q$, the account anchor $\alpha$ and an in-progress block segment $x$. The mode byte describes the segment.

| Mode | Byte | Meaning |
| --- | --- | --- |
| none | 0 | No block in progress. Disprove starts with a zero segment. |
| partial | 1 | The recorded segment consists of entries disproved in a block in progress. |
| own | 2 | The segment starts from an authenticated entry for this core and folds invalid entries ahead of it. |

A ledger is the pair $(\mathsf{root},N)$ of its history tree. Its 32-byte bound root is $\mathsf{H}_{\mathsf{LEDGER}}(\mathsf{root}\|N)$.

| Field | Meaning |
| --- | --- |
| $\mathsf{id}$ | Long-lived account identifier. |
| $\mathsf{balance}$ | Integer balance up to $\mathsf{MAX\_MONEY}$. |
| $\mathsf{receivedCoins}$ | Indexed tree of received coin IDs, with root and next index $n$. Empty, it holds the sentinel alone at index 0. |
| $\mathsf{pending}$ | Outgoing leaves since the last finalisation, fillers included, with root $R$ and count $N$. |
| $\mathsf{finalisations}$ | Append tree of entries recorded by Ratchet, with root and count $F$. |

With $\beta$ a private 16-byte blind, the hashes use the field layouts in [Hashes](#hashes).

$$
\begin{aligned}
\mathsf{keys} &= \mathsf{H}_{\mathsf{KEYS}}(\mathsf{id}\|\mathsf{currentSlot}\|\mathsf{nextSlot}),\\
\mathsf{coins} &= \mathsf{H}_{\mathsf{COINS}}(\mathsf{receivedRoot}\|R\|\mathsf{balance}\|n\|N),\\
\mathsf{core} &= \mathsf{H}_{\mathsf{CORE}}(\mathsf{keys}\|\mathsf{coins}\|\mathsf{finalisationsRoot}\|F\|\beta),\\
\mathsf{excl} &= \mathsf{H}_{\mathsf{EXCL}}(q\|\alpha.\mathsf{root}\|\alpha.N\|x),\\
\mathsf{cm} &= \mathsf{H}_{\mathsf{ACCOUNT}}(\mathsf{core}\|\mathsf{excl}\|\lambda.\mathsf{root}\|\lambda.N\|\mathsf{mode}).
\end{aligned}
$$

A sigil commits to $\mathsf{core}$. An account proof states $\mathsf{cm}$, including the actual stored $x$ at every mode. Exclude and Disprove can change the excluded point without changing the core. Exclude and Disprove keep the blind. Every other transition takes its output blind from the output state's opening in its witness, and the relations place no constraint on it. A wallet samples Genesis's blind at random. It opens each later new core under a fresh blind, the first 16 bytes of $\mathsf{H}(0x1c\|\mathsf{seed}\|\mathsf{prior}\|\mathsf{content})$, where $\mathsf{prior}$ is the previous blind and $\mathsf{content}$ the new core under the zero blind. That derivation is wallet behaviour, which a verifier cannot see. The committed tree roots and counts bind the leaves, and the wallet keeps frontiers and openings to use them. An outgoing leaf never changes after it is appended.

A **finalisation** records the pending tree and its publication ledger in $\mathsf{H}_{\mathsf{FIN}}(R\|\ell_{\mathsf{pub}}.\mathsf{root}\|N\|\ell_{\mathsf{pub}}.N)$. Ratchet records it after proving that the sigil is the first entry authenticated by the account’s MAC for that rotation. Ratchet empties the pending tree and advances the current key slot.

<a id="anchor-prefix-invariant"></a>

The account anchor $\alpha$ is a prefix of $\lambda$. Genesis sets both to the genesis ledger for the account. Ratchet sets both to the landing ledger. Exclude authenticates the tiles under a ledger on the same chain, moves the anchor forward to that ledger and keeps the newer ledger state. Disprove keeps both ledgers. Send preserves the ledgers, and each Receive can advance the ledger state along the same chain. Exclude advances over entries whose visible window list is absent or matches the running head $q$. A Disprove step can extend $q$ through completed segments between Exclude steps, so the head can cover entries newer than $\alpha$ while the account is preparing to advance it.

#### ID

An account ID binds its genesis ledger $\ell$, its first nullifier digest $\mathsf{nf}_0$ and the first MAC key commitment $C_0$.

$$
\mathsf{id}=\mathsf{H}_{\mathsf{ID}}(\ell.\mathsf{root}\|\mathsf{nf}_0\|C_0\|\ell.N).
$$

The account relations use the nullifier digest bytes. Consensus derives them from the verified x-only publication key. The first MAC key remains secret and its commitment makes the account’s ID depend on it.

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

A signed sigil carries the x-only publication key $P$, the account core $\mathsf{core}$, the anchor’s leaf count $N_a$, a BIP340 signature $\mathsf{sig}$ and the 16-byte MAC tag $t$. These fields form the canonical standalone encoding.

```text
P[32] ‖ core[32] ‖ N_a_le64 ‖ sig[64] ‖ t[16]
```

The verifier looks up the ledger $a$ at count $N_a$ in its own history. Write $\widehat a=\mathsf{H}_{\mathsf{LEDGER}}(a.\mathsf{root}\|a.N)$ for its bound root. The sigil’s digest and tag are

$$
d=\mathsf{H}_{\mathsf{XI}}(\mathsf{nf}\|\mathsf{core}\|a.\mathsf{root}\|a.N),\qquad
t=\mathsf{H}_{\mathsf{TAG}}(d\|K)[0:16].
$$

The tag uses the first 16 bytes of the digest in output order. $K$, $C$ and $d$ each occupy 32 bytes. The authorisation digest is $\mathsf{H}_{\mathsf{AUTH}}(d\|t)$. A sigil’s authenticated list entry is the pair $(d,t)$. Consensus authenticates a sigil’s BIP340 signature and records its pair. The account proves whether each tag is valid under the MAC key committed by that key slot.

The sigil anchor $a$ controls when consensus accepts the signature. The account anchor $\alpha$ controls the exclusion interval and the landing check. The wallet initially signs at $\alpha$, and can refresh its excluded point and prepare proof while retaining the same signed sigil and $a$.

#### Signature

The account signs the message $\mathsf{H}(0x06\|\mathsf{core}\|\widehat a\|t)$ with its BIP340 publication key. The signature is the encoding of the nonce point $R_{\mathsf{sig}}$ followed by the response scalar $s$. The bound root makes a signature at one anchor count fail at the same count in a different history.

Consensus verifies account signatures individually or in BIP 458 aggregates. The admitting party verifies the full signature before queueing a submission. The publication leaf for an ordinary sigil is $\mathsf{H}_{\mathsf{PUBL}}(\mathsf{H}_{\mathsf{AUTH}}(d\|t)\|\mathsf{publisher}\|\mathsf{head})$, where $\mathsf{head}$ is the nullifier’s list head after processing the block. Two valid signatures over the same pair give the same leaf for the same publisher and head. The nonce and response are outside the leaf. The relation checks a leaf opening and its list-head link as described under [Landing](#2-landing). A deposit sigil uses a separate leaf construction.

#### LeanXMSS signatures

The validator uses a single stateful leanXMSS service key for root attestations, and under validator sequencing for blocks and receipts. The profile is generalised XMSS with SHA3-256 and checksum Winternitz of radix 256. It uses height 32, 31-byte nodes, an 18-byte public parameter, and a 21-byte randomizer. There are 18 message digits and two checksum digits. The public key encodes the tree root followed by the public parameter (49 bytes). Its service ID is $\mathsf{H}(0x3b\|\mathsf{publicKey})$.

```text
signature = leaf_index_le32 ‖ randomizer[21] ‖ chains[20][31] ‖ siblings[32][31]
```

The 1,637-byte signature orders its chains by digit and its siblings from leaf to root. The profile and signature encoding are pinned by the [leanXMSS primitive verification vectors](spec/leanxmss-primitive-vectors.json). The application digests in this specification use the [unproven protocol hash](#hashes).

The active range consists of whole bottom subtrees of $2^{16}$ leaves. The first quarter is reserved for roots, the second for blocks and the second half for receipts. Each duty durably reserves one leaf before releasing a signature. Receipt slots are keyed by their message digest. Root slots are keyed by $\mathsf{H}(0x2d\|\mathsf{net}\|N_{\mathrm{le64}})$, where $N$ is the root's leaf count in the validator's ledger, so the key attests at most one root at each count. Before a root is signed, the validator's ledger must still have the root of its per-network checkpoint, the latest count and root it has allowed, at that count, and a later root moves the checkpoint. Every root the key signs on a network therefore lies on one history. Block slots are keyed by $\mathsf{H}(0x13\|\mathsf{net}\|\mathsf{ordinal}_{\mathrm{le64}})$, so a block slot commits to one message at that ordinal on that network. A repeat of the same message at its slot returns the same signature. Each duty refuses another message at a reserved slot and refuses fresh signatures after exhausting its range. [The validator key](consensus.md#the-validator-key) describes signer persistence and operation.

#### Receipt

A receipt promises inclusion under the admitting party’s pinned key. Its signed digest and encoding depend on the sequencing mode.

| Mode | Signed digest | Receipt bytes |
| --- | --- | --- |
| L1 | $\mathsf{H}(0x07\|\mathsf{publisherKey}\|\mathsf{canonicalSigil})$ | 64-byte BIP340 signature |
| Validator | $\mathsf{H}(0x33\|\mathsf{serviceID}\|d\|t)$ | 1,637-byte leanXMSS signature |

The L1 digest includes all 152 bytes of the standalone sigil, including its Schnorr signature. The validator digest binds the pair $(d,t)$, so the receipt remains valid for another valid Schnorr signature over that pair. The verifier recomputes $d$ using the authenticated ledger at the sigil’s count. The admitting party verifies the account signature before issuing either receipt. Both receipt digests bind the issuer and use domains distinct from the bundle, root and block digests.

#### Sigil bundle

Under L1 sequencing the publisher aggregates the account signatures in the same order as its encoded sigils and signs the compact body. Integers are little-endian.

```text
group = anchor_count_le64 ‖ entry_count_u8 ‖ (P[32] ‖ core[32] ‖ nonce[32] ‖ t[16]){entry_count}
bundle = publisher_key[32] ‖ publisher_sig[64] ‖ aggregate_response[32] ‖ group+
bundle_message = H(0x26 ‖ publisher_key ‖ aggregate_response ‖ group+)
```

The entries are strictly increasing by (anchor count, x-only key, core, tag), comparing the byte strings lexicographically after comparing the count numerically. Each group contains 1 to 255 entries. The same count starts another group only when the previous group for that count is full. A bundle with $m$ sigils in $g$ groups takes $128+9g+112m$ bytes. A verifier checks the publisher’s BIP340 signature, then the account aggregate over the ordered entries and the anchor roots in its history. Under validator sequencing the same groups constitute the L2 block’s body.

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
* $C_{\mathsf{cur}}:=0^{32}$ and $\mathsf{nextSlot}:=0^{32}$. The account is never ratcheted.
* $\mathsf{id}:=\mathsf{H}_{\mathsf{ID}}(\ell.\mathsf{root}\,\|\,\mathsf{nf}_{\mathsf{cur}}\,\|\,0^{32}\,\|\,\ell.N)$, with a zero first MAC key commitment.
* $\mathsf{anchor}:=\mathsf{ledgerState}:=\ell$, $q:=x:=0^{32}$ and mode none.
* $\mathsf{balance}:=0$, $\mathsf{receivedCoins}$ and $\mathsf{finalisations}$ empty.
* $\mathsf{pending}$ contains the block’s deposit coins in order, with $N$ their number, at most $4^{D_P}$. A deposit account is never appended to, so its tree may fill every position.

Its core $\mathsf{core}(\Sigma_{\mathsf{dep}})$ uses a zero blind, so every party computes the same value. The account hides nothing, and anyone can check its coins. It has no account proof and needs none, since it is never the input of a transition. A receiver establishes it through the deposit sigil instead (see [Deposit coins](#deposit-coin-proof)).

The rule for L1 blocks with more than 4,096 qualifying deposit outputs is [future work](#future-work).

#### Deposit sigil

Consensus finalises the deposit account by inserting the **deposit sigil**

$$
\xi_{\mathsf{dep}}=\mathsf{H}_{\mathsf{XI}}(\mathsf{nf}_{\mathsf{dep}}(\ell)\,\|\,\mathsf{core}(\Sigma_{\mathsf{dep}})\,\|\,\ell.\mathsf{root}\,\|\,\ell.N)
$$

as the first accepted sigil of block $h$, with leaf $\mathsf{H}_{\mathsf{SIGIL}}(\xi_{\mathsf{dep}}\,\|\,0^{32}\,\|\,0^{32})$: it has no signature and no publisher, and each absent field is 32 zero bytes. Consensus produces it from the L1 block, and every full node recomputes it. Its anchor is the root at height $h-1$. The deposit’s window key has no ordinary occurrence of its own. Its nullifier is specific to $\ell$. Matching it with another deposit anchor or with a signed sigil requires a hash collision. For a signed sigil, consensus verifies the signature under the supplied key and computes $\mathsf{H}_{\mathsf{nf}}$ from that key in the unproven family. An account witness may contain the same digest bytes as a deposit nullifier. That equality alone supplies neither an admissible signed sigil nor an opening of the deposit sigil’s commitment.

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
* **Tree counts and indices**: Unsigned 64-bit integers, bounded by the tree’s positions (see [Trees](#trees)).

Balance arithmetic is integer arithmetic without modular wraparound. Every output balance is range-checked. These bounds do not replace bridge issuance accounting.

### Ledger

The ledger is defined from its [blocks](#blocks) upward: the [accumulator](#ledger-accumulator) commits to their history, the [consensus rules](#consensus-rules) determine which sigils enter it, and the [parameters](#parameters) set the acceptance and retention windows. Read them in this order to understand the roots used by the relations.

#### Blocks

The ledger is an append-only sequence of L2 blocks (see [L2 blocks and sequencing](#l2-blocks-and-sequencing)). Each block contains its accepted sigils, led by a deposit sigil if it carries the deposits of an L1 block. Consensus suppresses repeats of the same digest and tag under one nullifier over the $B$-block window (see [Parameters](#parameters)).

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
* $\mathsf{windowRoot}$ is the root of the indexed **window** keyed by nullifier digest. Its keys appeared in the most recent $B$ Shielded CSV blocks, this one included. Each gap leaf also holds the key’s current list head. A deposit may contribute a live key with an empty head.
* $\mathsf{sigilRoot}$ is the root of the block’s sigil tree. Its leaves are the accepted sigils in order, the deposit first if present. Each ordinary leaf attributes its sigil to the L1 publisher’s x-only key or the validator’s service ID, according to the sequencing mode.

For each nullifier, the accepted ordinary entries in one block form a **segment**. Build it from the end of the list with an empty suffix of $0^{32}$, folding each $(d,t)$ into $\mathsf{H}_{\mathsf{ENT}}(d\|t\|\mathsf{rest})$. The first accepted entry is outermost. The block links its segment onto the prior live head with $\mathsf{H}_{\mathsf{OCC}}(\mathsf{prev}\|\mathsf{segment}\|\mathsf{ordinal}_{\mathrm{le64}})$. All ordinary leaves for that nullifier in that block carry the same post-block head. A block without an ordinary entry for the key adds no link. The window preserves the head while the key stays live. When the last occurrence leaves the window, a new entry starts again over $0^{32}$.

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

In block $n$ the window retains keys from blocks $(n-B,n]$. Under L1 sequencing the ledger processes authenticated bundles in DA order and visits the sigils of each bundle in that bundle’s canonical order. Under validator sequencing it visits the sigils in the canonical order of the block. An ordinary candidate requires an authenticated account signature over a fresh anchor. A prior entry under the same nullifier suppresses it if the pair $(d,t)$ matches and the prior ordinal lies in $(n-B,n)$, or it was accepted earlier in block $n$. A distinct pair can enter the same block or window, even with an invalid MAC under the account’s secret key. Consensus has no MAC key. The reserved root-query nullifier ($0^{31}$ followed by the byte `0x01`) and entries beyond the tree or history limits are refused. A renewed occurrence under an already-live nullifier uses another sigil leaf and the existing window position.

Under L1 sequencing, consensus reads bundles authenticated by the pinned BIP340 publisher. Under validator sequencing, it reads blocks with valid service signatures under the pinned validator key and verifies their batch aggregate. The ledger attributes ordinary entries to that key’s service ID. A configured deposit sigil is placed first in its block and built by consensus.

A window of depth $D_W$ holds at most $4^{D_W}-2$ keys. A block holds at most $4^{D_S}$ sigil leaves. The history accepts no further block once it holds $4^{D_L}-1$ leaves. A validator-sequenced block holds at most 65,535 sigils. A history prefix proof can be reflexive.

#### Parameters

* **Sequencing mode**: L1 sequencing or validator sequencing (see [L2 blocks and sequencing](#l2-blocks-and-sequencing)), fixed per deployment as a consensus parameter.
* **Protocol version**: A number naming the consensus rules and encodings a deployment runs. A change to either takes a new version.
* **DA identifier** $\mathsf{daId}$: On Bitcoin, the **DA marker** is a configured hex string encoding a whole-byte txid prefix. A transaction is a candidate for a published sigil bundle or validator batch only if its txid, in standard display byte order, starts with the decoded prefix. An empty marker matches every txid. A matching transaction must still carry a publication that passes the consensus checks for its sequencing mode.

  For network identity derivation, encode the marker as its configured UTF-8 text preceded by its byte length as a 32-bit little-endian integer. For example, `5c05` and `5C05` match the same txids and derive different network identities.
* **Network identity** $\mathsf{net}$ names a ledger history. Its preimage is encoded as follows.

  ```text
  H(0x2c ‖ version_le32 ‖ A_le32 ‖ B_le32 ‖ mode_u8
       ‖ marker_len_le32 ‖ marker_utf8 ‖ publisher ‖ sequencer ‖ nonce[32] ‖ proofs)
  ```

  Mode 0 means L1 sequencing and mode 1 means validator sequencing. Each key slot is either the byte `0x00` for absence or `0x01` followed by the 32-byte identifier. Under L1 sequencing the publisher slot holds the x-only publisher key and the sequencer slot is absent. Under validator sequencing both slots hold the validator’s service ID. The proof byte is `0x00` for Mock or `0x01` followed by the 32-byte MORPS family key. The 32-byte nonce distinguishes new deployments with otherwise identical parameters. The genesis leaf commits to the identity, and the validator signs roots and blocks under it. The L1 chain, scan origin, bridge script and configured genesis deposit are outside this preimage. Deployments differing only in those settings need distinct committed parameters.

* **Publisher and validator keys.** The L1 publisher signs L1 bundles and receipts with its pinned BIP340 key. The validator signs root attestations in either mode and also blocks and receipts under validator sequencing. The validator’s full service public key is pinned for verification. Rotating it under L1 sequencing updates the clients’ trust configuration and preserves the network identity. Under validator sequencing it creates a new network identity.

* **$T_{\mathsf{L1}}$**: The L1 block time, about 600 seconds on Bitcoin. It is a property of the L1, not a protocol choice.
* **$T_{\mathsf{L2}}$**: The L2 block time. Under L1 sequencing it is not a parameter, and $T_{\mathsf{L2}}\ge T_{\mathsf{L1}}$. Under validator sequencing it is a deployment parameter that may be shorter than $T_{\mathsf{L1}}$. $A$ and $B$ are counted in L2 blocks, so their shortest duration in time is $A\cdot T_{\mathsf{L2}}$ and $B\cdot T_{\mathsf{L2}}$. Shortening $T_{\mathsf{L2}}$ shortens both windows unless $A$ and $B$ grow with it.
* $\mathsf{BRIDGE\_SCRIPT}$: The L1 output script that receives deposits (see [Deposit coin](#deposit-coin)).
* **$A\ge1$ (`MAX_ANCHOR_AGE`)**: The maximum anchor age, in Shielded CSV blocks. A sigil published in block $n$, with anchor at height $a$, is admissible only if its anchor is a ledger prefix and:
  $$
  1\le n-a\le A.
  $$
* **$B\ge1$ (`UNIQUENESS_WINDOW`)** is the window length in Shielded CSV blocks, used for live list heads, exact repeat suppression and the relation bounds on exclusion tiles and landings.
* **$A\le B$** ensures any later replay of a pair accepted at anchor age at least one is still suppressed or already stale. It gives a prepared sigil initially anchored at the account’s excluded ledger a long enough landing window. A contested sigil can still require a fresh prepare proof to show earlier invalid entries. The bound also allows candidate expiry to be shown at a window that covers its full admission interval.
* **$B'\ge B$ (retention)** is a node-local storage bound. Retaining more blocks enables older proof requests and preserves the same admission rules and ledger roots.

## Relations

Start with the [shared verification rules](#shared-verification-rules), which establish root authentication and state binding. The [subroutines](#subroutines) provide reusable checks for the [account transitions](#account-transitions). The final group describes [prepare proofs and coins](#prepare-proofs-and-coins), connecting ledger evidence to the coins recipients can credit.

The notation $h(\ell)$ and the consensus rules the relations rely on are those of [Consensus rules](#consensus-rules). Transition inputs implicitly include the predecessor proofs described under [Account-proof binding](#account-proof-binding).

There are two kinds of proof. Every account transition makes an **account proof**, which stays with the account’s owner. $\mathsf{Prepare}$ makes a **prepare proof** $\pi_{\mathsf{prep}}$ over an account proof; it is the one proof a sender hands over. A coin has no proof of its own: it is a prepare proof with hash paths attached.

### Shared verification rules

[Root authentication](#root-authentication) explains why a proof of history extension needs an authenticated endpoint. [Account-proof binding](#account-proof-binding) then defines what every recursive proof must certify. Both rules apply to all the relations below.

#### Root authentication

Clients authenticate an adopted ledger’s bound root $\widehat\ell$ with the pinned validator’s [leanXMSS service signature](#leanxmss-signatures) over $\mathsf{H}(0x2d\|\mathsf{net}\|\widehat\ell)$. The client derives the network identity from its own configuration. It can then authenticate earlier ledgers with prefix proofs to that adopted ledger. The service signature authenticates the endpoint. A history proof establishes extension and carries no validator signature.

An account’s $\mathsf{ledgerState}$ is private, bound by its commitment. Its owner must not treat the account as anchored to an authenticated ledger unless that ledger is authenticated. Proving it a prefix of an authenticated root suffices.

A coin’s check binds its time to the proven finalisation. The $\mathsf{Receive}$ relation establishes that this time lies in the receiving account’s updated ledger history.

#### Account-proof binding

Each proof exposes one public digest, and nothing else:

* an account proof, the commitment $C_\sigma=\mathsf{cm}(\sigma)$ to its complete output state;
* a prepare proof, $\mathsf{prep}=\mathsf{H}_{\mathsf{PREP}}(\mathsf{auth}\|R\|N\|\mathsf{excl}\|\mathsf{form})$ when $f=\mathsf{false}$, or a finalisation $\mathsf{fin}=\mathsf{H}_{\mathsf{FIN}}(R\|\ell_{\mathsf{pub}}.\mathsf{root}\|N\|\ell_{\mathsf{pub}}.N)$ when $f=\mathsf{true}$.

The three commitments use distinct record kinds in their preimages. A relation checks the expected kind when it opens the corresponding record. Every other field is a private witness, the predecessor’s digest included. A proof handed over may travel with the preimage of its digest, which its holder checks against it.

Every non-genesis transition:

1. recursively verifies a predecessor proof: the account’s account proof, or for $\mathsf{Ratchet}$ the account’s own prepare proof with $f=\mathsf{false}$, which certifies the core of the committed state $\Sigma$ through $d$ (see [Prepare](#1-prepare));
2. opens the complete account commitment or, for Ratchet, the core certified by the prepare proof;
3. enforces the transition’s constraints; and
4. produces an account proof of the complete output state.

$\mathsf{Genesis}$ is the only account-proof base case. $\mathsf{Prepare}$ verifies an account proof and produces no account state. $\mathsf{Receive}$ additionally verifies the prepare proof of the incoming coin. The deposit account has no account proof: a deposit coin is credited by $\mathsf{ReceiveDeposit}$, which verifies only the receiver’s account proof and checks the deposit through its sigil (see [Coins](#4-coins)).

The predecessor proofs and commitment-opening witnesses are implicit in the relation inputs below.

### Subroutines

[newer](#1-newer) orders two ledgers on one chain, and [Landing](#2-landing) checks a finalisation. These helpers are called within relations and do not produce independent proofs.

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

<a id="2-verifysigil"></a>

#### 2. Landing

The shared check $\mathsf{next}$ decides that a verified prepare statement with $f=\mathsf{false}$ has landed next after its excluded point. The statement supplies $(d,t)$, $\mathsf{nf}$, $\mathsf{core}$, the sigil anchor $a$, the excluded point $(q,\alpha,x)$ and the form. The witness supplies an ordinary published leaf, its block and Merkle paths, a landing ledger $\ell_{\mathsf{pub}}$, a history prefix proof, and a suffix digest $\mathsf{rest}$.

1. Check $d=\mathsf{H}_{\mathsf{XI}}(\mathsf{nf}\|\mathsf{core}\|a.\mathsf{root}\|a.N)$.
2. Check that the landing block at ordinal $n$ is the newest leaf of $\ell_{\mathsf{pub}}$. Verify $\alpha\preceq\ell_{\mathsf{pub}}$ and $1\le n-h(\alpha)\le B$.
3. Open an ordinary published leaf under that block’s sigil root and obtain its head. Its authorisation and publisher are witness fields of the leaf hash.
4. Set $\mathsf{segment}:=\mathsf{H}_{\mathsf{ENT}}(d\|t\|\mathsf{rest})$ at form first, or $\mathsf{segment}:=x$ at form within. Require $\mathsf{head}=\mathsf{H}_{\mathsf{OCC}}(q\|\mathsf{segment}\|n)$.

At form first, the prepared entry must be outermost in the block segment. At form within, the account’s Disprove history authenticated the core’s entry and folded invalid entries ahead of it. This form can use a prepared digest with a different sigil anchor for the same core. The link to $x$ is what places that authenticated entry in the ledger. Under collision resistance, the link proves the relevant nullifier’s segment and its place after $q$. The leaf used for the opening can be another ordinary leaf with that same head. The verifier uses the account anchor $\alpha$ for the history proof and bound. This check uses Merkle and hash commitments and reads neither the account MAC key nor an account signature. The caller authenticates the ledger endpoint.

### Account transitions

[Genesis](#1-genesis) creates the initial state. An account can then [exclude entries from new blocks](#2-exclude), [disprove invalid tags](#disprove), [send coins](#3-send-outgoing-coins), [ratchet after publication](#4-ratchet), [receive coins](#5-receive-incoming-coin), or [receive deposits](#6-receive-deposit). Each entry presents its public statement, private witness and constraints in that order.

Each account transition exposes one digest, the commitment to its complete output state. Every account field is private.

Protocol parameters, including the uniqueness window $B$, are verifier-supplied configuration. Each recursive verification of an account or prepare proof uses the same configured $B$ as its enclosing verifier. In particular, the $B$ used to check exclusion tile spacing must equal the ledger’s actual uniqueness window. Authenticated tiles establish their contents, so the verifier still needs the configured window to determine how many blocks they cover. $B$ is thus a public input to every such verification, fixed by the verifier’s configuration. The statement tables below list the digest a proof exposes and do not repeat it. Root authentication remains external to these relations (see [Root authentication](#root-authentication)).

These relations produce a new account state. Genesis is the base case; every other transition verifies a predecessor proof.

<a id="genesis"></a>

#### 1. Genesis

Genesis outputs an account proof over $\mathsf{cm}(\sigma)$ for a new account. Its private inputs are a genesis ledger $\ell$ with $\ell.N\ge1$, a first key-slot opening $(\mathsf{nf}_0,C_0)$, the next slot digest and the opening of the output commitment. The verifier supplies $B\ge1$.

The account’s ID is $\mathsf{H}_{\mathsf{ID}}(\ell.\mathsf{root}\|\mathsf{nf}_0\|C_0\|\ell.N)$. Set the current and next slots from the witness. Set both ledgers to $\ell$, $(q,x)$ to zeros, mode to none, balance to zero and the received, pending and finalisation trees to their empty states. The account can receive before its first finalisation. Equal IDs bind the same first nullifier, MAC key commitment and ledger under collision resistance.

<a id="exclude"></a>

#### 2. Exclude

Exclude takes an input account and predecessor proof, the target ledger $\ell$, a history proof ordering it against the account’s ledger state and three authenticated window tiles. Its output proof commits to the complete new state.

1. Set the new ledger state to $\mathsf{newer}(\sigma.\mathsf{ledgerState},\ell,b,\pi_{\mathsf{hist}})$.
2. Set $h_0=h(\alpha)$ for the input account anchor. Verify each tile’s block leaf at ordinal $h_j$ under $\ell$, with $0\le h_j-h_{j-1}\le B$ and $h_3=h(\ell)$.
3. Start the running head at the input $q$. A verified gap for the current nullifier resets it to zero. A verified present leaf must carry the running head.
4. Set the new anchor to $\ell$ and the new $q$ to the running head. Preserve the core, blind, $x$ and mode.

Each tile covers its last $B$ blocks. A tile can repeat to fill a step with fewer than three distinct tiles. The account anchor is already a prefix of the input ledger state. The history proof between that state and $\ell$, together with the tile height checks, places the old anchor on $\ell$’s history.

<a id="disprove"></a>

#### Disprove

Disprove verifies its predecessor account proof and opens the current slot’s MAC key by requiring $\mathsf{H}_{\mathsf{KEYCOMMIT}}(K)=C_{\mathsf{cur}}$. It takes at most 56 fold slots and can start with an optional own entry. Each slot can fold an invalid entry, end a block, or do both in that order. An empty slot leaves the state unchanged. Its output proof commits the updated $q$, $x$ and mode and preserves both ledgers and the core.

1. Start from the recorded segment $x$, interpreted as zero at mode none.
2. An optional own entry requires mode none. Compute its $d$ from the current nullifier, the current core and a witness sigil anchor. Compute its valid tag from $K$. Set $x:=\mathsf{H}_{\mathsf{ENT}}(d\|t\|\mathsf{rest})$, with the suffix $\mathsf{rest}$ supplied by the witness, and set mode own.
3. For each invalid entry folded in front of the segment, require $t\ne\mathsf{H}_{\mathsf{TAG}}(d\|K)[0:16]$ and set $x:=\mathsf{H}_{\mathsf{ENT}}(d\|t\|x)$. A fold from mode none sets mode partial. Folding follows reverse accepted order.
4. Ending a block at ordinal $j$ requires mode other than own. Set $q:=\mathsf{H}_{\mathsf{OCC}}(q\|x\|j)$, $x:=0^{32}$ and mode none. An own segment remains in $x$ until it is used at a within-form landing.

Disprove constructs a proposed head or segment. Exclude and Landing authenticate it against the ledger. An earlier valid tag cannot be folded as invalid under the same committed key. The first valid entry for a rotation is the only one that can satisfy the finalisation checks on that history, assuming the relation constraints and commitments hold.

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
3. Append the outgoing leaves $\mathsf{H}_{\mathsf{OUT\_COIN}}(c_k.\mathsf{seed}\,\|\,c_k.\mathsf{recipient}\,\|\,c_k.\mathsf{value})$ at indices $N$ through $N+15$ of the pending tree, through its frontier, preserving every existing leaf. Set $\sigma'.N:=N+16$, which must not exceed $4^{D_P}$.
4. Set the mode to none and preserve the remaining fields. The blind is the output opening's.

An unused slot holds a filler (see [Coin](#coin)). $\mathsf{Send}$ does not check the seeds, which are the sender’s to choose. The outgoing leaf has no anchor, so $\mathsf{Send}$ constrains none. A coin’s time is established when it is [checked](#4-coins).

<a id="ratchet"></a>

#### 4. Ratchet

Ratchet outputs an account proof of the complete ratcheted state. Its predecessor is the account’s own prepare proof of a sigil ($f=\mathsf{false}$). The witness supplies the committed input core’s opening, the landing, the opening of the former next slot $(\mathsf{nf}',C')$ and the new next slot digest.

1. Verify the prepare proof and run [$\mathsf{next}$](#2-landing) on its statement and landing.
2. Verify that the input state and blind open the statement’s core and that its current nullifier equals the statement’s $\mathsf{nf}$. The statement’s excluded point, used in step 1, supplies the relevant ledger and list constraints.
3. Append the finalisation of the input pending tree at $\ell_{\mathsf{pub}}$ and clear the pending tree. Refuse if no finalisation can be appended.
4. Require $\mathsf{H}_{\mathsf{KEYSLOT}}(\mathsf{nf}'\|C')$ equal to the input next slot. Move the opening into the current slot and set the next slot to the supplied digest.
5. Set $(q,\alpha,x)=(0^{32},\ell_{\mathsf{pub}},0^{32})$, mode none and ledger state $\ell_{\mathsf{pub}}$. Preserve the ID, balance and received set. The blind is the output opening's.

The sigil commits to the input core. Updating the account’s exclusion evidence while its sigil is live leaves the signed core available for Ratchet.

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
| Coin | Its prepare proof, outgoing leaf, path and index, and, when $f=\mathsf{false}$, the landing witness (see [Coins](#4-coins)). |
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
7. Set the mode to none and preserve the remaining fields. The blind is the output opening's.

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

Prepare verifies an account proof and authenticates a statement chosen by the private bit $f$. It produces a prepare proof and leaves the account unchanged.

For $f=\mathsf{false}$, check that the account anchor equals the account’s ledger state. Check that the witness $K$ opens $C_{\mathsf{cur}}$. Use the witness sigil anchor $a$ with the current nullifier and core to compute $d$, then compute $t$ and $\mathsf{auth}=\mathsf{H}_{\mathsf{AUTH}}(d\|t)$. The excluded point is the account’s $(q,\alpha,x)$. The form is within (1) at mode own and first (0) otherwise. With the account’s pending root and count $(R,N)$, expose

$$
\mathsf{prep}=\mathsf{H}_{\mathsf{PREP}}(\mathsf{auth}\|R\|N\|\mathsf{excl}\|\mathsf{form}).
$$

The wallet initially uses its account anchor as $a$. A subsequent Prepare can use the same $a$, core and MAC after the wallet has updated its excluded point. The proof does not require $a=\alpha$. The absolute anchor root for the signature is authenticated outside the relation.

For $f=\mathsf{true}$, verify that the witness finalisation opens in the account’s finalisations tree at an index below its count $F$. Expose $\mathsf{fin}=\mathsf{H}_{\mathsf{FIN}}(R\|\ell_{\mathsf{pub}}.\mathsf{root}\|N\|\ell_{\mathsf{pub}}.N)$. Ratchet checked the landing that created this finalisation. An account can hand over any past finalisation without retaining the earlier account proof.

Recipients receive the statement opening needed to check their coin under $(R,N)$. A sender proves its state once per pending tree. Each account send appends 16 leaves, fillers included. A handoff reveals the pending count and the recipient’s coin index, with sibling leaves represented by hashes. Anyone holding two handoffs from one batch can recognise the same pending root and count. A later handoff of a coin from that finalisation exposes the same pair. Ratchet empties the pending tree, so later batches do not accumulate that count or inherit those leaves.

<a id="publication-proofs"></a>

#### 2. Publication proofs

A ledger service can locate the first publication of $(d,t)$ under a nullifier after a supplied starting ledger count. The service returns the published record, its path under the block’s sigil root and the block’s history opening. In an ordinary record, recompute the leaf from its authorisation, publisher and list head. For a deposit, recompute the deposit leaf. The block is checked as the newest of its publication ledger. The proof uses hashes and authenticates its contents relative to that ledger. A prepared coin and Ratchet also need the [Landing](#2-landing) check from the prepare statement. A successful landing additionally establishes the entry’s position after the statement’s excluded point.

The landing witness also carries the prefix proof from the excluded ledger and, at form first, the segment suffix after the candidate. The sender can fetch list evidence to construct a new prepare proof when earlier entries require Disprove. The recipient can then use the refreshed statement with the same publication.

<a id="exclusion-proofs"></a>

#### 3. Exclusion evidence

A tile consists of the block leaf and position under a target ledger, plus an opening under the block’s window root. It shows that the nullifier digest lies within a gap, or that a window key equal to that digest has the reported list head. A ledger service chooses tiles for an interval. The client verifies them against the independently chosen endpoint and the configured window, three at a time in [Exclude](#2-exclude).

The service can additionally return the ordered per-block entries under a nullifier. The client checks that folding their segments and ordinal links from its known start reaches the authenticated window head. A gap authenticates an empty live list. The wallet uses the verified entries for Disprove and verifies candidate expiry against the pair.

<a id="coin-proofs"></a>

#### 4. Coins

A **coin** is a prepare proof $\pi_{\mathsf{prep}}$, the coin’s outgoing leaf, its path and index $i$ in the pending tree $\pi_{\mathsf{prep}}$ names, and, when $f=\mathsf{false}$, the sigil’s publication witness: the sigil leaf and its path, the block leaf and its history path, the prefix proof from the prepare statement’s excluded anchor and any segment suffix the landing uses. No prover runs to make one. Its check is hash-only beside the verification of $\pi_{\mathsf{prep}}$: a recipient runs it before proving $\mathsf{Receive}$, $\mathsf{Receive}$ runs it inside its proof, and the [bridge](#bridge) runs it in place of proving anything.

<a id="finalised-account-coin-proof"></a>

**Account coin.** Checking the coin $(\mathsf{seed},\mathsf{recipient},\mathsf{value})$:

1. Verify $\pi_{\mathsf{prep}}$, whose statement gives $R$ and $N$ and either the prepared sigil and excluded point or a finalisation.
2. Verify that the outgoing leaf $\mathsf{H}_{\mathsf{OUT\_COIN}}(\mathsf{seed}\,\|\,\mathsf{recipient}\,\|\,\mathsf{value})$ opens at index $i<N$ under $R$.
3. If $f=\mathsf{false}$, run [$\mathsf{next}$](#2-landing) on its statement and landing; the coin’s time is $\ell_{\mathsf{pub}}$.
4. If $f=\mathsf{true}$, the coin’s time is the finalisation’s $\ell_{\mathsf{pub}}$.

Every accepted account coin lies in the core committed by the first MAC-valid entry for that rotation. A prepared coin establishes this by its landing. A finalised coin relies on the sender’s Ratchet recording that landing. These are exactly the coins that publication finalises: every leaf of the committed pending tree, at indices below $N$.

$R$, $N$ and the time are the same for every coin one sigil finalises. One $\pi_{\mathsf{prep}}$ and one publication proof therefore serve all of them, and recipients can recognise coins paid in the same finalisation (see [Prepare](#1-prepare)).

<a id="deposit-coin-proof"></a>

**Deposit coin.** The deposit account has no account proof and so no prepare proof. $\mathsf{ReceiveDeposit}$ checks a deposit coin from public data instead, with the deposit sigil’s publication:

| Field | Meaning |
| --- | --- |
| $\ell$ | Ledger preceding the deposit block. |
| $(R,N)$ | The deposit tree: the block’s deposit coins in consensus order. |
| $i$ | Zero-based index of the deposit coin. |
| $\ell_{\mathsf{pub}}$, $\Pi_{\mathsf{pub}}$ | Publication ledger and the deposit sigil’s publication proof. |

1. Check $\ell.N\ge 1$. Compute $\mathsf{nf}_{\mathsf{dep}}(\ell)$, $\Sigma_{\mathsf{dep}}$ and $\xi_{\mathsf{dep}}$ from $\ell$ and $(R,N)$, as given under the [deposit account](#deposit-account) and [deposit sigil](#deposit-sigil).
2. Verify that $\Pi_{\mathsf{pub}}$ places the leaf $\mathsf{H}_{\mathsf{SIGIL}}(\xi_{\mathsf{dep}}\,\|\,0^{32}\,\|\,0^{32})$ in the $\mathsf{sigilRoot}$ at height $h(\ell_{\mathsf{pub}})$, the newest block of $\ell_{\mathsf{pub}}$.
3. Verify that the coin’s outgoing leaf opens at index $i<N$ under $R$.
4. Constrain $0\le\mathsf{value}\le\mathsf{MAX\_MONEY}$. A Bitcoin output cannot exceed $\mathsf{MAX\_MONEY}$, which is no lower than Bitcoin’s own limit on an output’s value, so this always holds for a real deposit and no deposit is made unreceivable by it.
5. The coin’s time is $\ell_{\mathsf{pub}}$.

No prepare proof and no exclusion evidence are involved. Under collision resistance, the deposit leaf enters a $\mathsf{sigilRoot}$ only by consensus inserting it from the L1 block or, for the genesis deposit, from its configuration. Consensus inserts one per deposit block, under a nullifier specific to that block’s $\ell$. The relation relies on the committed deposit leaf to bind $\ell$ and the coins’ order. A wrong $\ell$ or $(R,N)$ yields a different $\xi_{\mathsf{dep}}$.

> **Soundness note.** The commitment is binding and the blinding is fixed. A deposit tree other than the one consensus extracted from L1 therefore yields a different $\mathsf{core}(\Sigma_{\mathsf{dep}})$, hence a sigil in no $\mathsf{sigilRoot}$. The check shows that the coin is one of the deposits consensus recorded for that block, and nothing more. Whether consensus extracted L1 faithfully is the audit described under the [deposit flow](#deposit-flow).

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
* repeat suppression for the same digest and tag under a nullifier within the $B$-block window; and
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

Under validator sequencing it is also the admitting party (see [Preconfirmations](#preconfirmations)) and the sequencer. It orders admitted sigils into at most one block per $T_{\mathsf{L2}}$ and signs each block, its root and the network identity included. It posts the blocks to the DA layer in batches, in height order, and posts again a batch the DA layer loses. It is also the publisher, so ledger leaves attribute each sigil to the validator’s service ID.

<a id="publisher"></a>

**Publisher**

Publishers aggregate independently submitted
account signatures using BIP 458. Under L1 sequencing the publisher aggregates each
bundle: the DA bundle carries each public nonce and one response scalar over
its complete ordered list, and consensus rejects the whole bundle if the
aggregate fails. Under validator sequencing each block carries its sigils'
public nonces with no response and no signature but the validator's own over
the block, and the validator aggregates per batch: one response scalar over every sigil of every
block in the batch, in order. Consensus rejects the whole batch if that
aggregate fails, so a block's account signatures can be checked only with its
whole batch. Blocks can be regrouped into other batches by anyone who has their full signatures, which the validator's node serves and a one-sigil batch shows by itself; each block's validator signature binds its contents and ordinal whichever batch carries it. Each inclusion leaf
binds the key’s digest, the account core and anchor through the sigil digest, and the tag, publisher and list head. A wallet
checks the prepared entry and authenticates the landing before using
a publication for finalisation. The [bundle format](protocol.md#what-a-client-posts) and
[batch format](protocol.md#batches) specify the signing transcripts and
canonical encodings.

The publisher receives sigils from senders and returns their receipts. Under L1 sequencing it is the admitting party (see [Preconfirmations](#preconfirmations)). It collects admitted sigils into bundles, signs them and submits them to the DA layer. It retains the sigils and bundles durably and resubmits a bundle the DA layer loses. It may be a separate party from the validator. Under validator sequencing the validator is the publisher: the publisher service posts nothing, runs with the validator, submits each sigil to it and returns the validator’s receipt. There is no separate publisher key; ledger leaves attribute sigils to the validator’s service ID. Its service key signs ledger roots, L2 blocks and receipts.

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

[Genesis key generation](#genesis-key-generation) covers the account’s initial publication and MAC keys. [Mailbox keys](#mailbox-keys) covers how addresses and their keys are derived and used, and [Courier messages](#courier-messages) how wallets exchange encrypted messages through couriers. [Deposits](#deposits) covers address privacy, discovery and recovery. [Withdrawals](#withdrawals) covers payout scripts, claim openings and bridge acknowledgements. [Signing and retries](#signing-and-retries) explains when the wallet may retransmit or replace a candidate sigil. These are client responsibilities in addition to the proof constraints.

The wallet is the client-side implementation of the account relations. It holds the plaintext account state and keys, and follows these rules, which are not enforced by any circuit.

#### Genesis key generation

The wallet derives publication keys as non-hardened children by rotation index from the master key whose BIP32 master entropy is $\mathsf{H}(0x05\|\mathsf{seed}\|\widehat\ell)$, where $\widehat\ell$ is the bound genesis ledger root for the account. For index $i$, derive the 32-byte MAC key $\mathsf{H}(0x1b\|\mathsf{seed}\|\widehat\ell\|i_{\mathrm{le32}})$, and commit to it using $\mathsf{H}_{\mathsf{KEYCOMMIT}}$. Genesis uses index 0 for the current slot and commits to the slot at index 1. Ratchet advances the rotation index. These derivations let a restored wallet reconstruct its key slots from its seed, original ledger and rotation index. The wallet protects both key schedules and keeps the account blind private.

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

Everything a wallet sends through a courier is a **courier message**: an introduction, a coin handoff (which may carry a **note** from its payer, at most 2048 bytes and opaque to the wallet, which the payee keeps with the coin: what a service paid this way, such as the Lightning payout service, needs to know about the payment; where the payee's request carries its account identity, the coin's recipient may instead be derived from the note, as $\mathsf{H}_{\mathsf{bid}}(\mathsf{id},r)$ with $r$ a domain-separated hash of the exact note bytes, which the payee opens with those bytes), a payment request, the cancellation or decline of a request, a contact update, or a rotation acknowledgement. Each message is encrypted with HPKE ([RFC 9180](https://www.rfc-editor.org/rfc/rfc9180)) to the mailbox key $Q_R$ of the recipient’s address $b_R$, and posted to that address’s mailbox $\mathsf{mailbox}_R=\mathsf{H}_{\mathsf{addr}}(Q_R,b_R)$ as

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
* **Coin handoff:** the [coin](#4-coins) and the receipt of its sigil, or a coin with its publication proof or with a prepare proof of $f=\mathsf{true}$, posted to the mailbox of the address the coin pays. The outer handoff is sealed in base mode. When the payer opts in to attribution, it includes a separate authenticated HPKE seal with purpose `2` whose plaintext is the protocol byte-string hash of the wire-encoded handoff. The recipient can credit the handoff using the receiving mailbox key and the ordinary coin checks, even without a matching contact assignment after restore. Successful verification of the inner seal adds attribution.
* **Request:** a signed [payment request](#invoices-and-payment-requests), authenticated, from one contact to another.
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

The wallet catches its account up with Exclude, prepares with its current account anchor as the sigil anchor and records one live signed candidate before submitting it. Retries of a live candidate use the same signed bytes. Where the live sigil has landed behind invalid entries, the wallet checks the nullifier’s ordered list, runs Disprove and Exclude as needed and prepares the same signed candidate again. The sender delivers the refreshed proof to payees. If an earlier entry or the only published entry carries a valid tag for a different candidate, the wallet reports that another copy spent the state and cannot continue as if its own candidate landed.

The wallet can roll back an interrupted unsigned send or withdrawal while its saved pre-send state still applies. Once signed, it can replace the candidate only with authenticated expiry evidence. Let $a$ be the ordinal of its signed anchor and $D=a+A$ its last admissible block. Evidence opens the nullifier’s window at an ordinal $m$ in $[D,a+B]$ under a ledger extending the signed anchor. A gap suffices. For a present key, the proof reconstructs the authenticated list head from the empty head or a starting link at or before $a$, with all entries of $(a,D]$ opened and the later block segments through $m$ linked. It must show the exact $(d,t)$ absent from $(a,D]$. A timeout or stale-anchor response supplies no such proof.

After establishing expiry and updating the account’s exclusion evidence, the wallet can prepare and sign again for the same pending coins under the same key. It saves the replacement before submitting, obtains a new receipt when available and sends the new handoff or withdrawal claim. A landed candidate that passes the landing check is applied by Ratchet. A signed sigil’s prior receipt remains a statement about that candidate.

<a id="wallet-confirmations"></a>

#### Confirmations

The wallet checks receipts using the pinned key and the digest for its sequencing mode. The sender keeps the receipt with its live candidate. The recipient verifies the receipt and authenticates the sigil anchor. It checks the recipient address, replay protection, outgoing-leaf membership and the prepare proof. The handoff associates the signed sigil with the prepare statement by its nullifier digest, core and sigil-anchor count. For finalisation, the landing check uses the pair in the verified prepare statement. The wallet can reuse a verified prepare statement for another coin in its pending tree. A refreshed prepare proof for a contested sigil must itself verify. The node or archive can supply publication evidence. A recipient credits a prepared coin once the landing check and Receive succeed. For a proof of an already recorded finalisation the recipient uses its stated publication ledger, and verifies the recorded finalisation from the prepare proof. A failed handoff does not establish failure of every handoff using the same sigil.

### Security considerations

Clients verify every proof they accept; proof-serving services are not trusted for correctness. The protocol still relies on three parties:

* **[Validator](#validator).** Light clients trust it to enforce the consensus rules and build the accumulator behind the roots it signs, and never to sign two roots at one height. Under validator sequencing they also trust it to post every block it signs to the DA layer. Full nodes reject an invalid sigil and recompute every deposit sigil from L1. Two signed roots at one height are transferable evidence of equivocation. A withheld block shows only as its absence from L1 (see the trust note under [L2 blocks and sequencing](#l2-blocks-and-sequencing)). No penalty in this version.
* **Admitting party** (see [Preconfirmations](#preconfirmations)). Trusted to publish each receipted sigil before its anchor expires. For anchor height $a$, the deadline is $a+A$. A receipt and authenticated evidence that its $(d,t)$ was absent through its deadline demonstrate a broken inclusion promise. Distinct pairs can share a nullifier and one block. This version defines no penalty.
* **[Bridge](#bridge).** Trusted with custody of the deposited BTC and to pay every withdrawal it acknowledged. The acknowledgement and the coin show an unpaid claim, and L1 alone shows a withdrawal key paid twice or outflow exceeding inflow. No penalty in this version; the multisig limits what one signer can do.

A signed root authenticates the validator’s history; full nodes check its consensus validity, while light clients trust the validator (see [Root authentication](#root-authentication)). A receipt promises inclusion but does not authorise an account transition. Recipients verify coin statements and their landing or recorded finalisation. A contested landing can require a refreshed prepare proof from the sender.

On privacy, the DA layer exposes each sigil’s publication key, core commitment, anchor count, nonce and tag. A recipient learns what its coin exposes: the sender’s pending root $R$, its count $N$, the prepared entry, its anchor and excluded point or the finalisation, the coin’s time, and the path of its own leaf. Recipients can compare $R$, $N$ and the time to recognise coins paid in the same finalisation. The pending tree is emptied at every finalisation, so its roots and paths do not link two finalisations of one account (see [Prepare](#1-prepare)). The rest of the sender’s state, including its balance, received set and earlier account anchors, stays private. Deposits and withdrawals are public on L1, so the wallet never reuses a deposit address or a withdrawal script (see [Wallet](#wallet)).

The bridge learns the coin and its prepare proof’s statement; the payout reveals $s$ and $v$. The commitment $w$ is never opened on the ledger, so it provides no public link between the coin and payout.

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
* **L1 deposit overflow.** Before enabling L1 deposits, support building a full 4,096-coin [deposit tree](#deposit-account) and verifying its inclusion proofs. Define a deterministic rule for every qualifying [deposit output](#deposit-coin) beyond that capacity, including how its value is credited or how the BTC can be recovered. The demo credits only the configured [genesis deposit](#genesis-deposit).
* Deposits and forced inclusion under validator sequencing. Both need each L2 block to name the L1 height it was built against: an *L1 origin*, never decreasing and below the block’s L1 confirmation height. Advancing it is an obligation. The block that advances it past an L1 block must take in that block’s deposits and any sigils posted directly to it, in L1 order. Consensus also bounds how far the origin may trail L1. This also needs a rule that stops the validator from letting a forced sigil’s anchor go stale by producing L2 blocks faster than it advances the origin.

* Multisig via FROST.
* Forward secrecy for recipients of courier messages, which needs interactive key ratchets.
* Padding courier messages so that their sizes do not reveal their kinds.
* Network-level anonymity towards couriers, so that a courier cannot link the addresses one client collects or posts to.
* Limiting spam to mailboxes, which accept posts from anyone. A sender holding one genuine receipt can still make a wallet verify a proof for each distinct junk handoff.
* Proving ownership of an address in zero knowledge instead of revealing its mailbox opening.
* Wallets on several devices, whose contact updates could fork.
