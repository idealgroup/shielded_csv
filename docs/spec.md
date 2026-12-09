# Shielded CSV protocol specification

*Authored by: https://ideal.group/*
*Draft revision · 9 December 2026*

Shielded CSV is a private payments protocol designed for high throughput and low latency. Accounts keep their state and validity proofs off-chain and exchange coins directly. For each current nullifier, the first publication with a valid message authentication code (MAC) selects the state the account can finalise.

BTC enters through L1 deposits, which consensus finalises as outgoing coins of a public deposit account. BTC leaves through withdrawals: coins addressed to commitments to L1 output scripts. The bridge holds the deposited BTC and pays those scripts once the coins are finalised.

This draft specifies how ordinary sigils are authenticated as the account’s keys advance with Ratchet. It specifies SHA3-based leanXMSS signatures for ledger roots, validator-sequenced blocks, L1 publisher bundles, inclusion receipts and bridge withdrawal acknowledgements. Each service uses one pinned public key with a lifetime of up to $2^{32}$ signatures. Together these changes affect wallet-derived account IDs, state commitments, signing messages, proof statements, wire formats and ledger roots. Deploying this revision requires a new consensus version, a fresh network nonce and a new history. Nodes and wallets must version their stored data before reading the new formats. The checked-in implementation and [format guide](protocol.md) still describe consensus version 24. Its recursive proofs are stubs, `mint` is unbacked demo issuance, and the software is unaudited and intended for test funds only.

Read the [Overview](#overview) for the concepts and payment flows, then the [Specification](#specification) for the data structures and ledger rules. The [Relations](#relations) define the proof constraints; both Specification and Relations are normative. [Operation](#operation) explains how nodes and wallets use them, including trust assumptions, and [Future work](#future-work) lists unresolved extensions.

## Overview

Begin with [accounts and coins](#accounts-and-coins) to understand private state and value transfers, then [sigils and finalisation](#sigils-and-finalisation) to see how that state is committed on-chain. The [payment](#payment-flow) and [deposit](#deposit-flow) flows put these concepts together. Use the [notation guide](#notation-guide) as a reference for the formal sections.

### Accounts and coins

An account’s state is private to its owner. It holds a balance, the coins received, the coins sent since its last finalisation, a record of its finalisations, and an **account proof** that every transition producing it was valid. Transitions happen off-chain. $\mathsf{Send}$ debits the balance and appends outgoing **coins**, values addressed to recipients. $\mathsf{Receive}$ credits a coin once it is shown to lie in a sender state that has been finalised. The account proof stays with its owner and is extended at each transition. A sender gives the recipient a **coin proof** containing a prepare proof, the outgoing coin and its opening in the pending tree. To credit the coin the recipient also needs evidence that its batch was finalised.

Consensus orders candidate sigils. The account relations use that order to select at most one finalisation under the current keys. An account may perform multiple off-chain transitions between finalisations. It finalises the resulting state by publishing a **sigil** that nullifies its previously finalised state and commits to the new one.

### Sigils and finalisation

An outgoing coin becomes receivable when its sender’s state wins a finalisation. At Genesis the account starts with $i=0$. Each Ratchet advances $i$ by one. The account commits in advance to a publication-key digest $\mathsf{nf}_i$ and a commitment to a separate secret $K_i$. The sigil $\xi_i$ carries the public key $P_i$, the state commitment $\mathsf{cm}(\Sigma_i)$, the anchor, a Schnorr signature and a MAC. The MAC authenticates the unsigned sigil digest with $K_i$. The Schnorr signature authenticates that digest and MAC together.

Consensus can check Schnorr and publish distinct candidates for the same nullifier. The first candidate under the current nullifier after Genesis or the last Ratchet’s publication block whose MAC verifies under $K_i$ wins, in accepted ledger order. Someone able to forge Schnorr can add candidates and delay settlement. On an authentic ledger, a candidate with an invalid MAC cannot prevent a later valid candidate from winning. This rule assumes sound proofs and an unforgeable MAC under the account’s secret key.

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

The diagram shows two successive finalisations. Each $\mathsf{keys}_i$ commits to the nullifier and MAC key commitment at index $i$. $\mathsf{Ratchet}$ sets the anchor to the root $\ell_i$ the sigil was published in. Between finalisations, $\mathsf{Exclude}$ moves it forward, to $\ell_i'$, over blocks in which it proves there was no valid MAC under the current key, and the account signs its next sigil at that anchor.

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
  {$\sigma_{1,m}$\\[3pt] \begin{tabular}{@{}l@{}}\scriptsize$\mathsf{anchor}=\ell_0'$\\\scriptsize$\mathsf{cur}=\mathsf{keys}_1$\\\scriptsize$\mathsf{next}=\mathsf{keys}_2$\end{tabular}};
\node[state, e2] (s21) at (5.2, 0)
  {$\sigma_{2,1}$\\[3pt] \begin{tabular}{@{}l@{}}\scriptsize$\mathsf{anchor}=\ell_1$\\\scriptsize$\mathsf{cur}=\mathsf{keys}_2$\\\scriptsize$\mathsf{next}=\mathsf{keys}_3$\end{tabular}};
\node (dots) at (8.3, 0) {$\cdots$};
\node[state, e2] (s2n) at (11.4, 0)
  {$\sigma_{2,n}$\\[3pt] \begin{tabular}{@{}l@{}}\scriptsize$\mathsf{anchor}=\ell_1'$\\\scriptsize$\mathsf{cur}=\mathsf{keys}_2$\\\scriptsize$\mathsf{next}=\mathsf{keys}_3$\end{tabular}};
\node[state, e3] (s31) at (16.6, 0)
  {$\sigma_{3,1}$\\[3pt] \begin{tabular}{@{}l@{}}\scriptsize$\mathsf{anchor}=\ell_2$\\\scriptsize$\mathsf{cur}=\mathsf{keys}_3$\\\scriptsize$\mathsf{next}=\mathsf{keys}_4$\end{tabular}};

% ---------------- Committed states ----------------
\node[final, c1] (S1) at (0, 3.3)
  {$\Sigma_1=\sigma_{1,m}$\\[3pt] \begin{tabular}{@{}l@{}}\scriptsize$\mathsf{anchor}=\ell_0'$\\\scriptsize$\mathsf{cur}=\mathsf{keys}_1$\\\scriptsize$\mathsf{next}=\mathsf{keys}_2$\end{tabular}};
\node[final, c2] (S2) at (11.4, 3.3)
  {$\Sigma_2=\sigma_{2,n}$\\[3pt] \begin{tabular}{@{}l@{}}\scriptsize$\mathsf{anchor}=\ell_1'$\\\scriptsize$\mathsf{cur}=\mathsf{keys}_2$\\\scriptsize$\mathsf{next}=\mathsf{keys}_3$\end{tabular}};

% ---------------- Sigils on the DA layer ----------------
\node[sigil, c1] (X1) at (0, 6.4) {$\xi_1=(P_1,\mathsf{cm}(\Sigma_1),\ell_0',\mathsf{sig}_1,t_1)$};
\node[lbl, above=2pt of X1] {finalised at ledger root $\ell_1$};
\node[sigil, c2] (X2) at (11.4, 6.4) {$\xi_2=(P_2,\mathsf{cm}(\Sigma_2),\ell_1',\mathsf{sig}_2,t_2)$};
\node[lbl, above=2pt of X2] {finalised at ledger root $\ell_2$};

\draw[dashed] (-2.2, 5.0) -- (18.8, 5.0);
\node[lbl, anchor=south east] at (18.8, 5.05) {on-chain};
\node[lbl, anchor=north east] at (18.8, 4.95) {off-chain};

% ---------------- Transitions ----------------
\draw[edge] (s1m.north) -- (S1.south) node[midway, right=3pt, lbl, align=left] {prepare};
\draw[edge] (S1.north) -- (X1.south) node[midway, right=3pt, lbl] {sign and publish};
\draw[edge] (X1.east) -| (3.2, 0) -- (s21.west);
\node[lbl, anchor=east] at (3.05, -0.7) {Ratchet};
\node[lbl, align=left, anchor=west] at (3.3, 1.4) {verifies $\Pi_1$ under $\ell_1$};

\draw[edge] (s21.east) -- (dots.west);
\draw[edge] (dots.east) -- (s2n.west);
\node[lbl, align=center] at (8.3, 1.45) {Send, Receive,\\Exclude};

\draw[edge] (s2n.north) -- (S2.south) node[midway, right=3pt, lbl] {prepare};
\draw[edge] (S2.north) -- (X2.south) node[midway, right=3pt, lbl] {sign and publish};
\draw[edge] (X2.east) -| (14.6, 0) -- (s31.west);
\node[lbl, anchor=east] at (14.45, -0.7) {Ratchet};
\node[lbl, align=left, anchor=west] at (14.7, 1.4) {verifies $\Pi_2$ under $\ell_2$};

\end{tikzpicture}
$$

Borrowing from the [Tachyon](https://tachyon.z.cash/) design, consensus prunes historical sigil data. Each block commits to the ordered occurrences in a recent window. An account can cover a longer interval by opening successive historical windows, which a verifiable RPC (vRPC) or archive can serve.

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
| Publication order | Receipt → first L1 confirmation → authenticated L2 inclusion | Receipt → authenticated L2 inclusion → first L1 confirmation |
| Additional trust before L1 publication | No validator-chosen ordering; light clients still trust signed roots | Validator must make signed blocks available and avoid conflicting blocks |
| Deposits | Defined in this version | Future work, except the [genesis deposit](#genesis-deposit) |

In either mode, senders submit to the [publisher](#publisher). Under L1 sequencing, the validator signs roots every full node can derive from L1; it does not order sigils. Under validator sequencing, the publisher runs with the validator and passes sigils to it.

An L2 block’s **ordinal** is its zero-based position in the ledger’s history tree: genesis has ordinal 0, followed by L2 blocks 1, 2, and so on. This is the block’s **Shielded CSV height**, used to count the $A$- and $B$-block windows.

Its **L1 confirmation height** is the height of the L1 block carrying it, where its sigils receive their first L1 confirmation (see [Confirmations](#confirmations)). The ledger leaf stores this L1 height under L1 sequencing and the ordinal under validator sequencing (see [Ledger accumulator](#ledger-accumulator)).

The validator posts consecutive L2 blocks in a **batch**: one DA payload carrying each block's sigils together with the ledger root after it. Under validator sequencing the validator is also the publisher, so a block carries no publisher key or signature of its own. The validator signs each block as a whole, with a [leanXMSS signature](#leanxmss-signatures) over

$$
\mathsf{H}_{\mathsf{blk}}(\mathsf{net},\ h,\ m,\ \ell),
$$

where $\mathsf{net}$ is the [network identity](#parameters), $h$ the block’s height, $m$ a domain-separated digest of the block’s sigils in their canonical encoding and $\ell$ the ledger root after the block. $\mathsf{H}_{\mathsf{blk}}$ has a domain separator of its own, distinct from those of a signed bundle, a signed root and a receipt. This signature is the only one over a block. It needs no publisher field: under validator sequencing the network identity names the validator as both publisher and sequencer. A block signature verifies only under the network identity the validator signed. A different protocol version or DA identifier changes that identity. Apart from the identity, which a full node derives from its own parameters, everything signed is in the batch. A full node verifies each block signature directly under the validator key pinned for this network. The signed height fixes the block’s ordinal. This mode does not bind an L2 block to the L1 state it was built against. Deposits and forced inclusion need that binding and remain future work.

**Trust.** Until a batch reaches L1, the validator is the only source of its L2 blocks. Full nodes can verify the validator’s signatures but cannot independently check the roots. The protocol trusts the validator to make signed blocks available and to sign only one block at each height. It can:

* withhold a signed block, keeping its confirmed payments invisible to others;
* sign conflicting blocks, orphaning wallets that ratcheted or received coins on the losing history; or
* stop producing blocks.

The validator controls how long this window lasts. Under L1 sequencing, L1 orders sigils before the validator signs roots: a publisher can delay publication but cannot choose different histories for different parties. Once a batch reaches L1, its contents and order are public. Two signed roots at one height provide transferable evidence of equivocation, but this version defines no penalty for equivocation or withholding (see [Future work](#future-work)).

### Payment flow

Alice sends a coin addressed to Bob and debits her balance. Its proof is **pending** until Bob can establish that Alice’s batch was finalised.

1. Alice catches her account up with $\mathsf{Exclude}$, so the account anchor equals its ledger state. She uses $\mathsf{Prepare}$ to certify the unsigned digest $d$, its correct MAC $t$ and the pending-coin tree, and signs $(d,t)$ with her current Schnorr key.
2. Alice submits the sigil and obtains an [inclusion receipt](#inclusion-receipts). She gives Bob the pending coin proof, including the prepare proof, the outgoing coin and its tree opening, the signed sigil and receipt. The [courier](#courier-messages) can deliver it encrypted.
3. Bob checks the pending proof, the recipient and the network. If the first occurrence of the nullifier after the signed anchor is $(d,t)$, Bob can verify the complete coin proof from public ledger evidence and credit it with $\mathsf{Receive}$. Alice may be offline.
4. If a different pair appeared earlier, Bob keeps the coin pending. Alice can privately prove that every earlier candidate in the interval has an invalid MAC. She then ratchets and delivers a complete coin proof using the recorded finalisation. One ratchet finalises the whole pending tree, however many recipients it has. If an earlier candidate had a valid MAC, it won and the later publication cannot finalise Bob’s coin.

An honest sender keeps one live sigil at a time. An outsider who can only copy that sigil cannot add a competing candidate under its key. An adversary who can forge Schnorr can force the contested path. Alice keeps her MAC key private on both paths. The coin’s time is the ledger immediately after the block containing the winning publication. Alice can deliver a proof of a recorded finalisation again later (see [Prepare](#1-prepare)).

A publisher fee, if used, is an outgoing coin in the same batch and needs the same settlement evidence. If a candidate expires without publication, Alice can replace the sigil under the [retry rules](#signing-and-retries). The replacement preserves every outgoing coin and its debit. Alice gives each recipient an updated coin proof.

### Confirmations

An inclusion receipt promises to publish one pair $(d,t)$ by its deadline. An L2 inclusion proof places that pair under an authenticated ledger root. L1 confirmations count Bitcoin blocks confirming its DA carrier. These observations describe publication. A recipient credits a payment only after verifying a complete coin proof that establishes first-valid settlement. Under validator sequencing, a recipient can check L2 evidence before the validator posts the block to Bitcoin, subject to the [validator trust assumptions](#validator).

<a id="preconfirmations"></a>

#### Inclusion receipts

The admitting party is the publisher under L1 sequencing and the validator under validator sequencing. It durably records an admissible submission and returns a [receipt](#receipt). It can issue receipts for two distinct candidates under the same nullifier and fulfil both promises. Only the first pair with a valid MAC can be used by Ratchet. The sender verifies the receipt under the issuer key pinned for this network and sequencing mode, then stores it with the signed candidate. Retrying the same pair adds no second ledger occurrence. A verified receipt and authenticated evidence that the exact pair was absent throughout the admission interval establish a broken inclusion promise.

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

1. The sender constructs the outgoing coin $(\mathsf{seed},w,v)$ with $\mathsf{Send}$. The transition binds $w$ into the outgoing leaf. The bridge checks its opening separately. It follows [Payment flow](#payment-flow), obtaining $\pi_{\mathsf{prep}}$ and a receipt.
2. The sender hands the bridge the **claim**: the ordinary coin proof, unencrypted, plus the opening $(s,r)$. It may go offline on the uncontested path.
3. The bridge checks the claim as a recipient checks a coin proof. It also checks that $w$ opens to $(s,r)$, that $(s,v)$ meets its conditions (see [Bridge](#bridge)), and that the coin’s withdrawal key is not in its paid set. It stores the claim and returns a [leanXMSS acknowledgement](#bridge-acknowledgement) for its withdrawal key. This is the bridge’s conditional promise to pay once the coin settles and satisfies its payout rules.
4. The bridge verifies first-valid settlement as a recipient would and waits for the winning publication to have $D$ L1 confirmations. A contested pending proof may need the sender’s completed coin proof. The bridge can then verify the withdrawal without proving an account transition itself.
5. The bridge records the withdrawal key as paid. It then pays $v$, less its fee, to $s$ from $\mathsf{BRIDGE\_SCRIPT}$, with an $\mathsf{OP\_RETURN}$ output carrying the key. The sender recognises the payout by the key.

After proving that the signed sigil expired unpublished and that no valid MAC won through the new signing anchor, the wallet can retry the same withdrawal coin under a replacement sigil. It gives the bridge an updated claim with the new $\pi_{\mathsf{prep}}$ and the same withdrawal key. The wallet rolls back a withdrawal only when recovering an interrupted unsigned attempt (see [Signing and retries](#signing-and-retries)). A payout requires finalisation of the coin. The payout is public on L1, and the bridge learns the coin, the statement of $\pi_{\mathsf{prep}}$ and the withdrawal opening. A finalised withdrawal cannot be refunded, so the sender trusts the [bridge](#bridge) to pay it. Fees are not otherwise specified in this version.

#### Lightning payments

Lightning payouts use a separate service outside the withdrawal flow, with its own wallet and a funded Lightning node. The
sender pays the service's standing payment request as an ordinary payment
([Payment flow](#payment-flow)), with the payout's instructions as the coin's
note ([Courier messages](#courier-messages)): a withdrawal id of its own, the
BOLT11 invoice or Lightning address, the amount, and a payment request of its
own for a refund. Once the service verifies first-valid settlement of the coin, it pays the invoice (for an address, a fresh invoice of
exactly the amount on each attempt); if Lightning keeps failing it returns
the coin to the refund request. The sender trusts the service with the coins
in between, and calls the payment made only when the preimage the service
reports hashes to the invoice's payment hash. Nothing about Lightning is
committed on the ledger: implementation consensus version 22 removed the
Lightning withdrawal destination that version 12 had added, and its hash
domain `0x12` is retired.

### Notation guide

The formal definitions below use the following notation. Ledger heights count L2 blocks unless explicitly labelled L1.

| Symbol or term | Meaning |
| --- | --- |
| $\sigma$, $\sigma'$ | Input and output account states of a transition |
| $\Sigma$ | The account state committed by a sigil |
| $\xi$ | A sigil with publication key, state commitment, anchor, Schnorr signature and MAC |
| $\xi_d$ | A sigil’s digest: its nullifier digest, commitment and anchor; also written $d$ |
| $\mathsf{cm}(\Sigma)$ | A hiding, binding commitment to the complete state |
| $\ell$; $h(\ell)$ | A ledger, the pair $(\ell.\mathsf{root},\ell.N)$ of its history tree’s root and leaf count; the height of its newest leaf, $\ell.N-1$ |
| Account anchor, $\Sigma.\mathsf{anchor}$ | Ledger through which there is no publication with a valid MAC under the current keys since the last finalisation or Genesis; set by $\mathsf{Ratchet}$, moved by $\mathsf{Exclude}$ |
| Sigil anchor, $\xi.\mathsf{anchor}=\ell_a$ | The ledger covered by the account’s proof when it prepared the sigil, at ordinal $a$. Eligible publication ordinals run from $a+1$ through $a+A$ inclusive. |
| Publication root, $\ell_{\mathsf{pub}}$ | Ledger whose newest block contains the sigil; also the time of the coins it finalises |
| $\pi_{\mathsf{prep}}$; $f$ | Prepare proof; its bit: $\mathsf{false}$ for a prepared sigil, $\mathsf{true}$ for a finalisation the account recorded |
| $\Pi_{\mathsf{pub}}$; tiles | Publication proof; authenticated window openings covering occurrences of a nullifier |
| $\pi_{\mathsf{hist}}$ | Prefix proof: one ledger’s history is a prefix of another’s |
| $R$, $N$; $i$ | Pending tree root and count; a zero-based coin index |
| $A$; $B$ | Maximum sigil-anchor age and occurrence-window width, in L2 blocks; $A\le B$ |
| L1 confirmation height | Height of the Bitcoin block carrying a sigil or L2 batch; distinct from the ledger’s L2 height |

## Specification

The specification first defines the [data structures](#data-structures) used in payments, then the [ledger](#ledger) that records their finalisation. Read these definitions before the proof relations; return to the field descriptions and parameters as needed.

### Data structures

The definitions begin with the [hashes](#hashes) every structure is built from, then the [account](#account) and its [ID](#id), [addresses](#address) and [coins](#coin). These describe the private state and the value an account sends or receives. The [withdrawal commitment](#withdrawal-commitment) addresses a coin to an L1 payout script. The [sigil](#sigil), its [signature](#signature) and the [sigil bundle](#sigil-bundle) describe what is published.

The [deposit coin](#deposit-coin), [deposit account](#deposit-account) and [deposit sigil](#deposit-sigil) show how L1 deposits fit the same model. [Invoices and payment requests](#invoices-and-payment-requests) define what a recipient gives a payer, and [integer bounds](#integer-bounds) apply throughout the protocol.

#### Hashes

The application hash functions below use SHA3-256 in the MORPS proof system’s fresh-sponge format ([MORPS](morps.md#2-hash)), under a tag whose type says its family. A 136-byte rate block holds 128 payload bytes and an 8-byte side channel, which no payload byte reaches. Block 0’s side channel is the family’s byte, a payload under 128 bytes is zero-filled to 128, every later block’s side channel is zero, and the last block closes with FIPS 202’s padding. A digest is therefore stock SHA3-256 of those bytes, and a payload of $n$ bytes costs $\max(1,\lceil n/128\rceil)$ permutations.

* **Proven** hashes, side-channel byte $0x14$, are those a proof opens. Each is exactly one 128-byte block. A **record** $\mathsf{H}_K(x)$ lays its fields $x$ out from byte 0, zeros after them, and the kind word $\texttt{"SCSV"}\,\|\,0^3\,\|\,K$ at bytes 120–127. A **tree node** is the payload of its four 32-byte children in order, with no kind word.
* **Unproven** hashes, side-channel byte $0x17$, are every digest no proof opens: seed derivations, signing messages, receipts, mailboxes, identifiers and withdrawal commitments. Their payload is $\mathsf{len}(d)_{\mathrm{le64}}\,\|\,d$, and a protocol string’s $d$ opens with its own one-byte tag from the [tag registry](protocol.md#hashing). $\mathsf{H}$ with a leading tag byte, as in $\mathsf{H}(0x22\,\|\,\dots)$, denotes this hash.

The side-channel byte keeps the families apart, so the same 128 payload bytes hash differently as a record and as a string. Integers are little-endian unless a field says otherwise. The proven records are:

| Kind $K$ | Record | Fields, by byte offset |
| --- | --- | --- |
| $0x01$ | $\mathsf{H}_{\mathsf{LEDGER}}$, a bound ledger root | root 0–31, $N$ 32–39 |
| $0x02$ | $\mathsf{H}_{\mathsf{BLOCK}}$, a ledger leaf | window root 0–31, sigil root 32–63, height 64–71 |
| $0x03$ | $\mathsf{H}_{\mathsf{SIGIL}}$, a sigil-tree leaf | $\mathsf{H}_{\mathsf{AUTH}}(d,t)$ for a published sigil or $\xi_{\mathsf{dep}}$ for a deposit, 0–31, public nonce 32–63, publisher 64–95 |
| $0x04$ | $\mathsf{H}_{\mathsf{GAP}}$, a gap leaf | key 0–31, next 32–63 |
| $0x05$ | $\mathsf{H}_{\mathsf{ACCOUNT}}$, the account commitment | keys 0–31, ledger 32–63, coins 64–95, blind 96–111 |
| $0x06$ | $\mathsf{H}_{\mathsf{KEYS}}$ | $\mathsf{id}$ 0–31, $\mathsf{keys}_{\mathsf{cur}}$ 32–63, $\mathsf{keys}_{\mathsf{next}}$ 64–95. The [deposit account](#deposit-account) specifies its two field values separately. |
| $0x07$ | $\mathsf{H}_{\mathsf{ACCOUNT\_LEDGER}}$ | $\mathsf{ledgerState}$ root 0–31, $\mathsf{anchor}$ root 32–63, finalisations root 64–95, and their counts 96–103, 104–111, 112–119 |
| $0x08$ | $\mathsf{H}_{\mathsf{ID}}$, an account ID | ledger root 0–31, $\mathsf{nf}_0$ 32–63, $C_0$ (zero for deposits) 64–95, ledger count 96–103 |
| $0x09$ | $\mathsf{H}_{\mathsf{ADDRESS}}$, an address | $\mathsf{id}$ 0–31, blind 32–63 |
| $0x0A$ | $\mathsf{H}_{\mathsf{OUT\_COIN}}$, an outgoing leaf | seed 0–31, recipient 32–63, value 64–71 |
| $0x0E$ | $\mathsf{H}_{\mathsf{COINS}}$ | received root 0–31, pending root 32–63, balance 64–71, received count 72–79, pending count 80–87 |
| $0x11$ | $\mathsf{H}_{\mathsf{SEND}}$, a coin ID | seed 0–31 |
| $0x12$ | $\mathsf{H}_{\mathsf{DEP}}$, a deposit coin's ID | seed 0–31 |
| $0x13$ | $\mathsf{H}_{\mathsf{XI}}$, a sigil digest $\xi_d$ | $\mathsf{nf}$ 0–31, $\mathsf{cm}$ 32–63, anchor root 64–95, anchor count 96–103 |
| $0x16$ | $\mathsf{H}_{\mathsf{DEP\_NF}}$, a deposit account's nullifier | ledger root 0–31, ledger count 32–39 |
| $0x17$ | $\mathsf{H}_{\mathsf{FIN}}$, a finalisation | $R$ 0–31, $\ell_{\mathsf{pub}}$ root 32–63, $N$ 64–71, $\ell_{\mathsf{pub}}$ count 72–79 |
| $0x40$ | $\mathsf{H}_{\mathsf{KEYCOMMIT}}$, a MAC key commitment | $K_i$ 0–31 |
| $0x41$ | $\mathsf{H}_{0x41}$, a commitment to the nullifier and MAC key commitment | $\mathsf{nf}_i$ 0–31, $C_i$ 32–63 |
| $0x42$ | $\mathsf{H}_{\mathsf{TAG}}$, the sigil MAC | sigil digest $d$ 0–31, $K_i$ 32–63 |
| $0x43$ | $\mathsf{H}_{\mathsf{AUTH}}$, a public authorization record | $d$ 0–31, MAC $t$ 32–63 |
| $0x44$ | $\mathsf{H}_{\mathsf{WINDOW}}$, a window leaf | nullifier key 0–31, successor key 32–63, list head 64–95 |
| $0x45$ | $\mathsf{H}_{\mathsf{OCC}}$, a list link | previous head 0–31, $d$ 32–63, $t$ 64–95, L2 block ordinal 96–103 |
| $0x46$ | $\mathsf{H}_{\mathsf{PREP}}$, a prepared sigil | $d$ 0–31, $t$ 32–63, $R$ 64–95, $N$ 96–103 |

The prepared branch uses kind $0x46$. Its former three-field kind $0x14$ is retired. These unproven-string labels supply the new wallet and wire domains:

| Label | Hash | Payload following the one-byte label |
| --- | --- | --- |
| $0x31$ | $\mathsf{H}_{\mathsf{KEYGEN}}$ | seed (32 bytes), bound genesis ledger root (32 bytes), Ratchet count (4-byte unsigned little-endian) |
| $0x32$ | $\mathsf{H}_{\mathsf{SIGN\_V2}}$ | unsigned sigil digest $d$ (32 bytes), MAC $t$ (32 bytes) |
| $0x33$ | $\mathsf{H}_{\mathsf{RCPT\_V2}}$ | issuer’s service ID (32 bytes), $d$ (32 bytes), $t$ (32 bytes) |
| $0x3b$ | Service ID | service signing public key (49 bytes) |

The fresh-sponge format above frames and length-prefixes each unproven string, including its label. The wallet profile sets $K_i=\mathsf{H}_{\mathsf{KEYGEN}}(\mathsf{seed},\mathsf{H}_{\mathsf{LEDGER}}(\ell_0.\mathsf{root},\ell_0.N),i_{\mathrm{le32}})$, where $\ell_0$ here denotes this **account’s genesis ledger**, which can be later than network genesis. A wallet must not wrap the 32-bit Ratchet count. The domains, field order and field widths above are protocol format.

The [worked test vectors](spec/ratchet-vectors.json) give the bytes for the current and next MAC keys, a complete standalone sigil, its receipt, and the list heads and ledger roots when three candidates share a nullifier in one block. The fixture supplies a network identity and public Schnorr test scalars as inputs.

#### Trees

The ledger and account trees in this section are fixed-depth 4-ary Merkle trees. A tree of depth $D$ has $4^D$ leaf positions, filled densely from index 0; leaf $i$ sits under digit $(i\gg 2k)\mathbin{\&}3$ at level $k+1$, least significant first. A node is the tree-node hash of its four children. An empty position at level $k$ is $Z_k$, with $Z_0=0^{32}$ and $Z_{k+1}$ the node of four $Z_k$. A path to a position is its index and three siblings at each level.

* An **append tree** binds its count: it is named by the pair $(\mathsf{root},N)$ of its root and leaf count, and holds fewer than $4^D$ leaves, so the position $N$ always exists. Appending needs its **frontier**, the path of position $N$, which is part of the state that holds the tree and is committed through its root. A **prefix proof** shows the tree of $N_1$ leaves a prefix of the tree of $N_2\ge N_1$: the paths of position $N_1$ in both, which agree left of the path and the older of which is empty right of it. A tree is a prefix of itself. The ledger’s history, an account’s pending tree and its finalisations are append trees.
* An **indexed tree** holds a set of 32-byte keys, ordered as byte strings, with sentinels $0^{32}$ and $1^{256}$. Its leaves are **gap leaves** $\mathsf{H}_{\mathsf{GAP}}(k\,\|\,k^+)$ in arrival order: leaf 0 is the sentinel gap $(0^{32},1^{256})$, and inserting $x$ rewrites the gap $(k,k^+)$ holding it to $(k,x)$ and appends $(x,k^+)$ at the next free index $n$. Absence of $x$ is one leaf with $k<x<k^+$. An insert is proven from the root by that leaf and the path of position $n$. It holds at most $4^D-2$ keys. An account’s received set uses this gap leaf. The window uses $\mathsf{H}_{\mathsf{WINDOW}}(k,k^+,q)$ with the same insertion order, successor rule and capacity. A split preserves the old key’s list head $q$ and sets the inserted key’s head to its window value. Both the sentinel and a present deposit key have the empty head. A gap proof opens the head along with the bounds.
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
| $\mathsf{nf}_{\mathsf{cur}}, C_{\mathsf{cur}}$ | Current publication key digest and MAC key commitment. |
| $\mathsf{nf}_{\mathsf{next}}, C_{\mathsf{next}}$ | Publication key digest and MAC key commitment promoted together at the next Ratchet. |

After $i$ completed Ratchets (zero at Genesis), the client holds a BIP340 secret with x-only public key $P_i$ and a separate secret 32-byte MAC key $K_i$. Define

$$
\mathsf{nf}_i=\mathsf{H}(0x29\,\|\,P_i),\qquad
C_i=\mathsf{H}_{\mathsf{KEYCOMMIT}}(K_i),\qquad
\mathsf{keys}_i=\mathsf{H}_{0x41}(\mathsf{nf}_i,C_i).
$$

The wallet derives a fresh Schnorr key and MAC key for each account and Ratchet index, under separate domains (see [Genesis key generation](#genesis-key-generation)). It calculates the nullifier digest from the x-only public key and supplies the digest to Genesis or Ratchet. The account commits to each digest together with its MAC key commitment. Exclude, Prepare’s prepared branch and Ratchet open the current commitment with the digest and private MAC key. At admission, consensus verifies the Schnorr signature and computes the nullifier from the supplied public key. Publish uses that accepted entry to bind the digest in the account proof to the publication key.

**Ledgers**

| Field | Meaning |
| --- | --- |
| $\mathsf{anchor}$ | Ledger through which no accepted sigil under $\mathsf{nf}_{\mathsf{cur}}$ has a MAC valid under $K_{\mathsf{cur}}$ since the last finalisation. Initially the interval starts after the genesis ledger. Ratchet resets the anchor to the publication ledger and Exclude advances it. |
| $\mathsf{ledgerState}$ | Latest ledger incorporated into the account’s proved state. |
| $\mathsf{finalisations}$ | Append tree of the account’s finalisations, one leaf a $\mathsf{Ratchet}$, named by its root and count $F$. |

A ledger is held as the pair $(\mathsf{root},N)$ of its history tree. Its 32-byte bound root is $\mathsf{H}_{\mathsf{LEDGER}}(\mathsf{root}\,\|\,N)$. Validators authenticate the network identity and bound root together as specified in [Root authentication](#root-authentication). The standalone sigil explicitly encodes the root and count.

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
\mathsf{keys}&=\mathsf{H}_{\mathsf{KEYS}}(\mathsf{id}\,\|\,\mathsf{keys}_{\mathsf{cur}}\,\|\,\mathsf{keys}_{\mathsf{next}}),\\
\mathsf{ledger}&=\mathsf{H}_{\mathsf{ACCOUNT\_LEDGER}}(\mathsf{ledgerState}\,\|\,\mathsf{anchor}\,\|\,\mathsf{finalisations}),\\
\mathsf{coins}&=\mathsf{H}_{\mathsf{COINS}}(\mathsf{receivedCoins}\,\|\,R\,\|\,\mathsf{balance}\,\|\,n\,\|\,N),
\end{aligned}
$$

with the field offsets of [Hashes](#hashes) and $\beta$ a 16-byte blind. The trees’ frontiers and contents are not part of the commitment; the client keeps them to append, insert and open leaves. An outgoing leaf never changes after it is appended.

A **finalisation** is the leaf $\mathsf{H}_{\mathsf{FIN}}(R\,\|\,\ell_{\mathsf{pub}}\,\|\,N)$: the pending tree a sigil finalised and the ledger it was published in. A sent coin is **finalised** once a sigil committing to a state whose pending tree contains it is the first accepted occurrence under the current nullifier with a valid MAC after the last finalisation (or genesis). $\mathsf{Ratchet}$ then appends that finalisation to $\mathsf{finalisations}$ and empties the pending tree, so every coin the account ever finalised lies in exactly one finalisation’s pending tree. The [coin proof](#4-coins) establishes this finalisation.

<a id="anchor-prefix-invariant"></a>

The **anchor invariant** has two parts. The account’s anchor is a prefix of its ledger state. From the block after the last finalisation (or genesis) through the anchor’s newest block inclusive, every accepted occurrence under the current nullifier has a MAC unequal to $\mathsf{H}_{\mathsf{TAG}}(d,K_{\mathsf{cur}})$ for that occurrence’s digest $d$. Genesis and Ratchet start the interval empty. Exclude extends it using authenticated occurrence lists. Send and Receive preserve the anchor and only extend or preserve the ledger state.

#### ID

An ordinary account’s genesis ledger $\ell$, first nullifier and first MAC key commitment fix its identifier:

$$
\mathsf{id}=\mathsf{H}_{\mathsf{ID}}(\ell.\mathsf{root}\,\|\,\mathsf{nf}_0\,\|\,C_0\,\|\,\ell.N).
$$

$C_0$ occupies the ID record’s salt field. The wallet computes $\mathsf{nf}_0$ from its genesis publication key before invoking Genesis. Genesis uses the same $(\mathsf{nf}_0,C_0)$ to open the ID and construct the current key commitment. Under hash binding, every genesis state with this ID starts at the same ledger with the same rule for verifying MACs. Disclosing the ID opening reveals the initial nullifier and $C_0$. The MAC key $K_0$ remains private, and the keys promoted by later Ratchets have independent commitments. The [deposit account](#deposit-account) uses zero in the salt field.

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

The bridge records paid coins under this key. A replacement coin proof for the same immutable leaf has the same key, so the bridge pays the debit at most once.

#### Sigil

An ordinary sigil carries the x-only BIP340 publication key $P$, an account commitment $\mathsf{cm}(\Sigma)$, an anchor naming ledger $\ell_a$, and an authentication pair $(\mathsf{schnorr\_sig},t)$. The account ID binds the first nullifier digest. At later Ratchet indices the previous finalised state commits to the digest and its MAC key commitment as the next keys. The digest of the unsigned body is

$$
d=\xi_d=\mathsf{H}_{\mathsf{XI}}(\mathsf{nf}\,\|\,\mathsf{cm}(\Sigma)\,\|\,\ell_a.\mathsf{root}\,\|\,\ell_a.N),\qquad
\mathsf{nf}=\mathsf{H}(0x29\,\|\,P).
$$

Prepare binds $\ell_a$ to the account’s anchor at the end of Exclude. Consensus checks it against the canonical ledger and the anchor-age rule. All computations of $d$ use the same root and count.

A standalone sigil is exactly 200 bytes in the following order: $P$ (32), $\mathsf{cm}(\Sigma)$ (32), raw anchor root (32), anchor leaf count (8-byte unsigned little-endian), BIP340 signature $R_{\mathrm{sig}}\,\|\,s$ (64), and MAC $t$ (32). This encoding fixes $d$ without a lookup. Ingest checks that the supplied root and count are exactly the canonical ledger at that count and that the anchor is fresh for the candidate block.

#### Signature

The owner computes the 32-byte MAC and BIP340 signature in this order:

$$
t=\mathsf{H}_{\mathsf{TAG}}(d,K_i),\qquad
\mathsf{schnorr\_sig}=(R_{\mathrm{sig}},s)=
\mathsf{BIP340.Sign}(sk_i,\mathsf{H}_{\mathsf{SIGN\_V2}}(d,t)).
$$

The sigil MAC $t$ is the 32-byte output of the protocol’s domain-separated keyed hash. Its inputs are the digest $d$ followed by the 32-byte secret key $K_i$. Consensus checks the Schnorr signature, individually or in a BIP458 aggregate. The account and coin proofs determine MAC validity. A published sigil leaf is

$$
\mathsf{H}_{\mathsf{SIGIL}}\big(\mathsf{H}_{\mathsf{AUTH}}(d,t),R_{\mathrm{sig}},\mathsf{publisher}\big).
$$

This leaf authenticates the pair $(d,t)$, nonce and attribution. Its 32-byte publisher field holds the service ID of the L1 bundle signer under L1 sequencing or the validator under validator sequencing. Account settlement identifies a publication by its pair and its winning block. A different valid Schnorr encoding of the same pair gives the same account authorization. The leaf excludes the Schnorr response scalar, which the publication carrier may aggregate. The [deposit sigil](#deposit-sigil) has its own leaf formula.

#### leanXMSS signatures

Validators, publishers and the bridge use one stateful SHA3-256 key per configured signing role. Glass uses the generalized XMSS algorithm in leanSig revision `3fec7a6472f83efa0d44e89caf0474e17e094b9a` with the following height-32 checksum parameters. These are a Glass parameter set derived with the authors’ SHA3 sizing rules. The bundled upstream SHA3 profiles cover heights 18 and 20. [Reference algorithm](https://github.com/leanEthereum/leanSig/blob/3fec7a6472f83efa0d44e89caf0474e17e094b9a/src/signature/generalized_xmss.rs) · [SHA3 parameter selection](https://github.com/b-wagn/hashsig-parameters/blob/95a80bcd3ac73f67d9a322a83b2b6819d36a5c66/parameters/sha.py) · [Signing vectors](spec/validator-vectors.json)

| Parameter | Glass value |
| --- | --- |
| Lifetime | One binary tree of height 32, with one leaf for every unsigned 32-bit index |
| One-time signature | Checksum Winternitz with eight-bit digits (radix 256), 18 message digits and two checksum digits |
| Message and randomizer | 32-byte Glass signing digest, 21-byte randomizer |
| Hash functions | The reference FIPS 202 SHA3-256 message hash (18 bytes), tweakable hash (31 bytes) and PRF (31-byte chain starts, 21-byte randomizers) |
| Public key | `root[31] ‖ public_parameter[18]`, exactly 49 bytes |

Use the reference checksum ordering, PRF, address encodings and truncation rules. A signature encodes `index_le32 ‖ randomizer[21] ‖ chain_values[20][31] ‖ siblings[32][31]`, exactly **1,637 bytes**. Chain values follow the reference digit order and siblings run from the leaf to the root. Verification uses the full unsigned index, including `0xffffffff` for the last leaf. Reject a wrong field length, trailing bytes or a signature that fails verification under the configured key. The public key and the 32-byte duty digest suffice for verification.

Computing the public root before first use requires all $2^{32}$ leaves. With 20 chains of 255 steps per leaf, this takes about 21.9 trillion chain hashes, plus the hashes that form the leaves and the tree. The authors measured 1,091 seconds on one M3 Pro thread for their height-20 SHA3 checksum profile. Scaling by the 4,096-fold increase in leaf count gives a rough estimate of 52 single-thread days per service key. Independent subtrees can be computed in parallel. [Performance measurements, §8 and Table 2](https://opencryptology.org/2025/055/versions/20260428T172000Z.pdf#page=35)

Clients and nodes obtain each service public key from trusted deployment configuration. Where a commitment or wire field identifies a signer in 32 bytes, use `service_id = H(0x3b ‖ service_public_key[49])`. Keys are independent across deployments and configured signing roles.

| Signer | Duty and 32-byte message |
| --- | --- |
| Validator in either mode | Ledger root over `H(0x2d ‖ network_id[32] ‖ bound_root[32])` |
| Validator under validator sequencing | L2 block over `H(0x13 ‖ network_id[32] ‖ ordinal_le64 ‖ H(0x2e ‖ groups) ‖ bound_root[32])`, or inclusion receipt over `H(0x33 ‖ service_id[32] ‖ d[32] ‖ t[32])` |
| L1 bundle publisher | `H(0x26 ‖ service_id[32] ‖ response[32] ‖ groups)` |
| L1 receipt issuer | `H(0x33 ‖ service_id[32] ‖ d[32] ‖ t[32])` |
| Bridge acknowledgement issuer | `H(0x10 ‖ service_id[32] ‖ withdrawal_key[32])` |

**Signing state.** Each key has one durable leaf allocator shared by all its duties, processes and failover instances. Reserve a leaf and persist the authorized statement before signing. Save the signed bytes before releasing them, and return those bytes on a completed retry. If a crash leaves a leaf’s use uncertain, burn it and retry the same statement at a fresh leaf. Restarts, resyncs and backup restores must never rewind the allocator. It must distinguish exhaustion after the final index from index zero. If a signer exhausts the key or cannot establish which leaves remain unused, it stops signing under that key. Previously issued signatures remain verifiable. [Service key replacement](#parameters)

A validator sequencer durably records its block and resulting root for each ordinal before releasing either signature. It signs only that block and root at that ordinal, including after a restart. Its block, root and receipt signatures share the $2^{32}$ leaves. The sequencer reserves enough signing capacity to fulfil its outstanding receipts.

#### Receipt

The receipt issuer signs $\mathsf{H}_{\mathsf{RCPT\_V2}}(\mathsf{issuer},d,t)$, where $\mathsf{issuer}$ is its stable service ID. The holder recomputes $d$ from the sigil, takes $t$ from it, and verifies the 1,637-byte signature under the issuer key pinned for its sequencing mode. The [receipt](#inclusion-receipts) promises inclusion of the pair $(d,t)$ by the sigil’s anchor deadline. Its digest binds the anchor through $d$. The holder authenticates that anchor on its network and needs a [coin proof](#4-coins) to establish payment. An authenticated complete window at the deadline can show that the promised pair was absent even when the same nullifier has other entries.

#### Bridge acknowledgement

For a withdrawal coin, the [withdrawal key](#withdrawal-commitment) is `H(0x0f ‖ seed[32] ‖ recipient[32] ‖ value_le64)`. The bridge signs `H(0x10 ‖ service_id[32] ‖ withdrawal_key[32])` and returns the 1,637-byte signature. The wallet recomputes the withdrawal key for its coin and verifies that signature under the bridge key pinned for that withdrawal. The bridge pin is outside the network identity and is independent of the keys that spend deposited BTC.

The wallet obtains the bridge pin from trusted deployment configuration before committing the withdrawal and keeps it with the withdrawal. An authenticated change of bridge acknowledgement key applies to new withdrawals. The bridge durably stores the accepted claim, withdrawal key and signed acknowledgement before returning it. A retry or a later coin proof for an already acknowledged withdrawal returns the stored evidence, including after restart or key replacement. The bridge checks the updated proof separately when determining whether to pay. The wallet records the acknowledgement and the actual payout separately.

#### Sigil bundle

A publisher authenticates its ordered sigils and their aggregate BIP458 response as a bundle. The aggregate message for each entry is $\mathsf{H}_{\mathsf{SIGN\_V2}}(d,t)$. A validator block uses the same entry ordering and a validator batch aggregates the messages in block and entry order.

Entries within a bundle or validator block strictly increase lexicographically by the byte strings $(\mathsf{H}_{\mathsf{LEDGER}}(\ell_a.\mathsf{root},\ell_a.N),P,d,t)$. Equality represents a repeated semantic pair even if the Schnorr nonces differ. Under L1 sequencing the order across bundles is the DA traversal order. Under validator sequencing the block ordinal sets the order across blocks.

A DA anchor group writes the raw anchor root (32 bytes), its unsigned little-endian leaf count (8), a nonzero one-byte group count $m$, then $m$ entries $(P,\mathsf{cm},R_{\mathrm{sig}},t)$ of 32 bytes per field. Each group therefore takes $41+128m$ bytes. Split a run sharing one anchor only after a full 255-entry group. A decoder requires this grouping and strict ordering, verifies that no trailing bytes remain, and validates each anchor at ingest.

Write `groups` for the concatenated anchor groups. Each bundle and each carried block has at least one entry. For each account signature the BIP458 input is its public key, signing digest and public nonce.

An L1 bundle encodes `publisher_id[32] ‖ publisher_sig[1637] ‖ response[32] ‖ groups`. The publisher signs $\mathsf H(0x26\,\|\,\mathsf{publisherId}\,\|\,\mathsf{response}\,\|\,\mathsf{groups})$. Ingest derives the service ID from the configured L1 bundle signing key, requires it to match the carried ID, and verifies the publisher’s [XMSS signature](#leanxmss-signatures) and the BIP458 account-signature aggregate over the complete entry order. The bundle occupies $1701+41g+128m$ bytes before Bitcoin framing for $g$ groups and $m$ entries. A one-entry bundle occupies 1,870 bytes.

A validator batch encodes `first_ordinal_le64 ‖ response[32] ‖ block+`. Each block is `len_le32 ‖ groups ‖ bound_root[32] ‖ validator_sig[1637]`, where `len` is the byte length of its groups. Its ordinal is the first ordinal plus its zero-based position. The validator signs $\mathsf H(0x13\,\|\,\mathsf{net}\,\|\,h_{\rm le64}\,\|\,\mathsf H(0x2e\,\|\,\mathsf{groups})\,\|\,\mathsf{boundRoot})$. The shared BIP458 response covers all entries in block and entry order. With $b$ blocks the batch occupies $40+1673b+41g+128m$ bytes. A batch with one block and one entry occupies 1,882 bytes.

A follower may skip a batch whose ordinals are all already in its ledger. Before applying or deferring any new block, it verifies all block headers and signatures under the configured validator key and checks the whole batch’s account aggregate. It skips ordinals already in its ledger and defers blocks that arrive before their predecessors. It accepts the next ordinal when all its entries pass admission and the computed post-block root matches the signed root. Accepted blocks remain in the ledger if a later block fails. The follower processes eligible carriers in DA order through the end of the DA block before replaying deferred sources. On replay it rechecks the complete batch from DA.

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

* $\mathsf{nf}_{\mathsf{cur}}:=\mathsf{nf}_{\mathsf{dep}}(\ell)=\mathsf{H}_{\mathsf{DEP\_NF}}(\ell.\mathsf{root}\,\|\,\ell.N)$, a proven record. An ordinary publication derives its nullifier with $\mathsf H_{\mathsf{nf}}$, in a separate hash domain. Consensus alone constructs deposit entries. Consensus and the receiver both compute it from $\ell$; it is never a free witness.
* $\mathsf{nf}_{\mathsf{next}}:=0^{32}$. The account is never ratcheted, so it is unused.
* $\mathsf{id}:=\mathsf{H}_{\mathsf{ID}}(\ell.\mathsf{root}\,\|\,\mathsf{nf}_{\mathsf{cur}}\,\|\,0^{32}\,\|\,\ell.N)$: the salt is zero.
* $\mathsf{anchor}:=\mathsf{ledgerState}:=\ell$.
* $\mathsf{balance}:=0$, $\mathsf{receivedCoins}$ and $\mathsf{finalisations}$ empty.
* $\mathsf{pending}$ contains the block’s deposit coins in order, with $N$ their number, at most $4^{D_P}$. A deposit account is never appended to, so its tree may fill every position.

The deposit key record is $\mathsf{H}_{\mathsf{KEYS}}(\mathsf{id},\mathsf{nf}_{\mathsf{dep}}(\ell),0^{32})$. It has no MAC key to commit to. Its commitment $\mathsf{cm}(\Sigma_{\mathsf{dep}})$ uses a zero blinding, so every party computes the same value. The account hides nothing, and anyone can check its coins. It has no account proof and needs none, since it is never the input of a transition. A receiver establishes it through the deposit sigil instead (see [Deposit coins](#deposit-coin-proof)).

The rule for L1 blocks with more than 4,096 qualifying deposit outputs is [future work](#future-work).

#### Deposit sigil

Consensus finalises the deposit account by inserting the **deposit sigil**

$$
\xi_{\mathsf{dep}}=\mathsf{H}_{\mathsf{XI}}(\mathsf{nf}_{\mathsf{dep}}(\ell)\,\|\,\mathsf{cm}(\Sigma_{\mathsf{dep}})\,\|\,\ell.\mathsf{root}\,\|\,\ell.N)
$$

as the first accepted sigil of block $h$, with leaf $\mathsf{H}_{\mathsf{SIGIL}}(\xi_{\mathsf{dep}}\,\|\,0^{32}\,\|\,0^{32})$. It has no Schnorr signature, MAC or publisher. Consensus derives it from the L1 block and each full node recomputes it. Its anchor is the ledger immediately preceding the deposit block. The window inserts its domain-separated deposit nullifier as a present key with empty head. ReceiveDeposit uses this deposit sigil’s inclusion in the block’s sigil tree. Ordinary published entries must derive their nullifier from their Schnorr key. An account witness can contain the same digest bytes as a deposit nullifier. An accepted ordinary publication with that digest would require a collision between the public-key and deposit-nullifier hash domains. An ordinary sigil leaf also commits to its MAC authorization record, while a deposit leaf commits directly to the deposit sigil digest.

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
| 2 | address | 64 bytes, required: the mailbox opening $Q\,\|\,b$ of the payee's diversified address, $Q$ x-only; the payer pays $b$ and posts the coin proof to the mailbox $\mathsf{H}_{\mathsf{addr}}(Q,b)$ |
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

Before debiting, the payer verifies the signature and requires the chain family and signed `NetworkId` to match the deployment configured in its wallet. It refuses version 0 requests. A recipient reissues older invoices and cards on the current deployment. A bare 32-byte address is not a request: it carries no mailbox key, so the payer could neither check who made it nor encrypt the coin proof. Parties share an address only as its mailbox opening, in a request or a contact card; a deposit address, which the depositor writes to L1, is the one exception.

Without a courier, the payer delivers the coin proof directly, sealed as on a courier. A payee that runs the courier it names, or names one unique to a payer, learns that payer’s network origin whenever it delivers.

**Signed requests.** Every request is signed by the key $Q$ of the address it pays, over

$$
\mathsf{H}_{\mathsf{req}}(s),
$$

where $\mathsf{H}_{\mathsf{req}}$ is a domain-separated hash and $s$ is the request’s network human-readable part, length-prefixed, followed by the bytes of its records in order with the signature record left out. $s$ covers the network’s human-readable part and every other record as received, including the deployment ID and unknown odd records. A request whose signature does not verify is refused. The signed hash $\mathsf{H}_{\mathsf{req}}(s)$ also names the request: it is the **request hash**, and the nonce makes it differ between requests that are otherwise the same.

The signature shows that the holder of the mailbox key $Q$ made the request with exactly its fields: nobody can change its courier, amount or memo without that key, so a party that learnt a request cannot route its coin proof to a courier of its own. It does not show ownership of the paid address $b$: anyone can pair $b$ with a key $Q'$ of their own and sign a valid request whose coin proof goes to the mailbox $\mathsf{H}_{\mathsf{addr}}(Q',b)$ (see [Mailbox keys](#mailbox-keys)). A payer therefore trusts a request for who sent it, and a wallet names a payee by the request's mailbox, never by $b$ alone. The signature names no sender. A request one contact sends another travels in an authenticated [courier message](#courier-messages), which proves its sender to the payer alone.

#### Integer bounds

* $\mathsf{MAX\_MONEY}$: The maximum amount in satoshis that an account's balance can contain.
* **Amounts**: Unsigned 64-bit integers, additionally constrained to $[0,\mathsf{MAX\_MONEY}]$.
* **Tree counts and indices**: Unsigned 64-bit integers, bounded by the tree’s positions (see [Trees](#trees)).

Balance arithmetic is integer arithmetic without modular wraparound. Every output balance is range-checked. These bounds do not replace bridge issuance accounting.

### Ledger

The [ledger accumulator](#ledger-accumulator) commits to block history. The [consensus rules](#consensus-rules) determine which sigils enter that history and the [parameters](#parameters) set the freshness and occurrence windows.

#### Blocks

The demo assumes one Bitcoin history and one append-only L2 history. “First” in the MAC rule means first in that L2 history. Receipt deadlines and coin proofs are checked against the same history. Fork choice, Bitcoin reorganisations and recovery across conflicting histories are outside the demo’s scope.

The ledger is an append-only sequence of L2 blocks (see [L2 blocks and sequencing](#l2-blocks-and-sequencing)). Each block contains its accepted sigils, led by a deposit sigil if it carries the deposits of an L1 block. Consensus records repeated nullifiers and suppresses exact semantic replays over the $B$-block window (see [Parameters](#parameters)).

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
* $\mathsf{windowRoot}$ commits to the post-block indexed map described below. Its keys are the distinct nullifiers from the last $B$ L2 blocks including this one. Each key’s value is the head of its ordered list of accepted ordinary occurrences.
* $\mathsf{sigilRoot}$ is the root of the block’s sigil tree, of depth $D_S$, whose leaves are its accepted sigils in order, the deposit sigil first. Each ordinary leaf records the stable service ID of the L1 bundle signer or the validator sequencer that published it.

The Shielded CSV height is the leaf’s zero-based index, also called the block’s ordinal. $h(\ell)=\ell.N-1$.

For a snapshot ending at ordinal $n$, start with the empty indexed window and process blocks in $(n-B,n]$ in increasing ordinal, truncating at genesis. Process each block’s entries in accepted order. On the first occurrence of a key insert it with head $\mathsf{EMPTY}=0^{32}$. For each ordinary sigil in block $h$, update that key’s head $q$ to

$$
q'=\mathsf{H}_{\mathsf{OCC}}(q\,\|\,d\,\|\,t\,\|\,h_{\mathrm{le64}}).
$$

The leaf is $\mathsf{H}_{\mathsf{WINDOW}}(k,k^+,q')$. Its successor $k^+$ follows the indexed tree’s gap rule. A deposit inserts its key with the empty head. To obtain the next snapshot, an incremental implementation must produce the same tree as rebuilding from the new range, including the removal of any expired occurrences. The genesis window contains the sentinel gap with empty head.

A gap opening certifies absence of a nullifier. For a present key, a proof opens its leaf and follows the chain of previous heads. A full list opening reaches $\mathsf{EMPTY}$. A proof restricted to a shorter interval may also stop after opening the first link whose ordinal is at or below its lower bound. Reversing those links gives canonical accepted order, including the order within a block. The authenticated block ordinal permits clipping the list at the account anchor and establishing which block contains the first valid pair. A page boundary alone cannot terminate this proof.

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

At block $n$, process candidates in ledger order, the deposit sigil first if present. An ordinary candidate must have an authenticated publisher, a valid Schnorr signature over $(d,t)$, a canonical anchor admissible for block $n$, and a publication key whose derived nullifier is admissible. The two window sentinels and the reserved root-query nullifier $0^{31}\,\|\,\texttt{01}$ cannot be accepted as ordinary keys. Full nodes compute the nullifier from $P$ and never accept a caller-supplied deposit key.

For each ordinary candidate, check for the same $(d,t)$ under its nullifier in earlier accepted entries in block $n$ and in earlier blocks of $(n-B,n]$. If found, the copy creates no further occurrence, regardless of its signature nonce or response. Otherwise the candidate can be accepted even if other pairs under the same nullifier precede it. Consensus appends every accepted pair to the rolling list without checking the MAC against a private key. The sigil tree records the same accepted order. Apply the [carrier authentication rules](#sigil-bundle) before any entry changes the ledger. On L1, state-dependent rules then determine acceptance per entry. For a validator batch, apply blocks in ordinal order. A block advances the ledger only if every listed entry passes admission in order and the computed root matches its signed post-block root. A state-dependent failure leaves previously applied blocks in place. Subsequent blocks must still extend the accepted tip at the next ordinal.

Under L1 sequencing, consensus accepts only bundles signed by the deployment’s publisher. The publisher may issue receipts for several distinct pairs with the same nullifier. Each receipt promises inclusion of its own pair. Only an authenticated proof that that pair is absent through the deadline establishes an inclusion breach on a canonical history.

Under validator sequencing, consensus checks each L2 block signature under the configured validator public key. Each block signature covers the network identity, its ordinal, its sigils and its post-block root. Consensus attributes every ordinary sigil leaf to the validator service ID.

In both modes the rule concerns published sigils. A deposit sigil enters its block without a publisher, since consensus builds it from L1.

A ledger-history proof, the history’s prefix proof, establishes that one ledger is a prefix of another. Prefix proofs may be reflexive: a ledger is a prefix of itself.

Each accepted occurrence occupies one sigil-tree position, up to $4^{D_S}$ per block. A new nullifier also consumes one of the $4^{D_W}-2$ available key positions in the post-expiration window. When the window has no free key positions, an existing key can still receive occurrences if the block has space. An expired key leaves the window once its last retained occurrence (or deposit) leaves. Deposit leaves and keys count against the corresponding capacities. There is no separate per-nullifier occurrence ceiling. Once the history holds $4^{D_L}-1$ leaves it accepts no further block. A validator-sequenced block also holds at most 65,535 sigils under its existing count encoding. The final bounds for transport and proof pages are release parameters to verify against the selected encodings.

#### Parameters

* **Sequencing mode**: L1 sequencing or validator sequencing (see [L2 blocks and sequencing](#l2-blocks-and-sequencing)), fixed per deployment as a consensus parameter.
* **Protocol version**: A number naming the consensus rules and encodings a deployment runs. A change to either takes a new version.
* **DA identifier** $\mathsf{daId}$: On Bitcoin, the **DA marker** is a configured hex string encoding a whole-byte txid prefix. A transaction is a candidate for a published sigil bundle or validator batch only if its txid, in standard display byte order, starts with the decoded prefix. An empty marker matches every txid. A matching transaction must still carry a publication that passes the consensus checks for its sequencing mode.

  For network identity derivation, encode the marker as its configured UTF-8 text preceded by its byte length as a 32-bit little-endian integer. For example, `5c05` and `5C05` match the same txids and derive different network identities.
* **Network identity** $\mathsf{net}$: Names one ledger history:

  $$
  \mathsf{net}=\mathsf{H}_{\mathsf{net}}(\mathsf{version},\ A,\ B,\ \mathsf{mode},\ \mathsf{daId},\ P_{\mathsf{pub}},\ P_{\mathsf{seq}},\ \mathsf{nonce}),
  $$

  Encode the fields as `0x2c ‖ version_le32 ‖ A_le32 ‖ B_le32 ‖ mode_u8 ‖ marker_len_le32 ‖ marker_utf8 ‖ publisher_option ‖ sequencer_option ‖ nonce[32]` and apply the unproven hash. Under L1 sequencing (`mode = 0`), the publisher field is `0x01 ‖ publisher_id[32]` derived from the publisher’s bundle signing key, and the sequencer field is `0x00`. Under validator sequencing (`mode = 1`), both fields are `0x01 ‖ validator_id[32]` derived from the same validator signing key. Nodes derive each service ID as `H(0x3b ‖ public_key[49])` from the raw public key pinned in trusted deployment configuration. The genesis leaf commits to the resulting network identity.

  A new deployment draws a fresh random 32-byte nonce so its ledger has a distinct identity. The L1 chain, DA scan origin, bridge script and [genesis deposit](#genesis-deposit) are outside the identity preimage. Deployments that differ only in those settings use distinct DA identifiers.
* **Publisher and validator keys.** Under L1 sequencing the publisher’s bundle signer, its receipt signer and the validator’s root signer have independent XMSS keys. A sigil leaf uses the publisher’s bundle service ID. Under validator sequencing a single validator key signs roots, blocks and receipts, and its service ID occupies the sigil leaf’s publisher field. Replacing the L1 bundle key or the validator-sequencing key changes the network identity and starts a new history. Clients obtain the public keys from trusted deployment configuration. An authenticated update can replace the L1-mode receipt or root key within the same history. For a planned update, select the receipt key by the sigil’s anchor ordinal and the root key by the attested ledger’s ordinal. Keep old public keys for their applicable intervals. The publisher must account for outstanding promises before retiring a receipt signer.

* **$B'\ge B$ (retention)**: A node-local storage bound, not a consensus parameter. Keeping exactly $B$ blocks suffices to maintain and restore the live occurrence window. Larger retention permits rebuilding older window snapshots. It changes neither sigil acceptance nor ledger roots. Historical proof availability needs each snapshot's whole $B$-block window, or snapshots stored separately, so $B'$ retained blocks do not imply $B'$ blocks of snapshot availability.

## Relations

Start with the [shared verification rules](#shared-verification-rules), which establish root authentication and state binding. The [subroutines](#subroutines) provide reusable checks for the [account transitions](#account-transitions). The final group describes [prepare proofs and coins](#prepare-proofs-and-coins), connecting ledger evidence to the coins recipients can credit.

The notation $h(\ell)$ and the consensus rules the relations rely on are those of [Consensus rules](#consensus-rules). Transition inputs implicitly include the predecessor proofs described under [Account-proof binding](#account-proof-binding).

An **account proof** certifies a transition’s complete output state and stays with its owner. A **prepare proof** $\pi_{\mathsf{prep}}$ certifies either a prepared publication or a recorded finalisation. A **coin proof** combines the prepare proof with a particular coin’s opening and, for a prepared publication, evidence that it won. One prepared publication can finalise many coins. The owner can resolve contested order privately in $\mathsf{Ratchet}$ and then produce coin proofs from the recorded finalisation.

### Shared verification rules

[Root authentication](#root-authentication) explains why a proof of history extension needs an authenticated endpoint. [Account-proof binding](#account-proof-binding) then defines what every recursive proof must certify. Both rules apply to all the relations below.

#### Root authentication

A root attestation encodes `bound_root[32] ‖ validator_id[32] ‖ signature[1637]` (1,701 bytes). The client derives the service ID from the validator public key pinned for the attested ordinal on its network and requires it to match the carried ID. It recomputes the bound root from the raw history root and count and verifies the root signature over its locally derived network identity and that bound root. Authentication takes place outside the account and coin relations. A history proof lets the client authenticate an earlier ledger as a prefix of the adopted ledger.

An account’s $\mathsf{ledgerState}$ is private, bound by its commitment. Its owner must not treat the account as anchored to an authenticated ledger unless that ledger is authenticated. Proving it a prefix of an authenticated root suffices.

A coin’s check binds its time to the proven finalisation. The $\mathsf{Receive}$ relation establishes that this time lies in the receiving account’s updated ledger history.

#### Account-proof binding

An account or prepare proof exposes one statement digest, in addition to the verifier’s protocol parameters.

* An account proof exposes $C_\sigma=\mathsf{cm}(\sigma)$, the commitment to its complete output state.
* A prepare proof with $f=\mathsf{false}$ exposes $\mathsf{H}_{\mathsf{PREP}}(d\,\|\,t\,\|\,R\,\|\,N)$ for body digest $d=\xi_d$, MAC $t$, and pending tree $(R,N)$. With $f=\mathsf{true}$ it exposes $\mathsf{H}_{\mathsf{FIN}}(R\,\|\,\ell_{\mathsf{pub}}\,\|\,N)$.

The three digests have distinct kind words. The holder checks the supplied preimage against the certified digest. The secret MAC key stays a private witness.

Every non-genesis transition verifies its predecessor proof, checks its private input state against the certified commitment, enforces its own constraints, and produces a proof of its complete output state. The predecessor is the previous account proof except for $\mathsf{Ratchet}$, which consumes its own prepare proof with $f=\mathsf{false}$ and opens the account commitment in $d$.

$\mathsf{Genesis}$ is the only account-proof base case. $\mathsf{Prepare}$ verifies an account proof and produces no account state. $\mathsf{Receive}$ additionally verifies the prepare proof in the incoming coin proof. $\mathsf{ReceiveDeposit}$ verifies only the receiving account’s proof and checks the unsigned deposit against ledger data. Bounded occurrence scans may use intermediate continuation proofs. Only a completed scan can discharge a transition’s history check.

The predecessor proofs and commitment-opening witnesses are implicit in the relation inputs below.

### Subroutines

[newer](#1-newer) orders two ledgers on one chain. [Publish](#2-publish) establishes which occurrence finalises a prepared state. Both are checks inside the relations that consume their results.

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

#### 2. Publish

Let $d=\mathsf{H}_{\mathsf{XI}}(\mathsf{nf}\,\|\,\mathsf{cm}\,\|\,\ell_a)$ and let $t$ be the MAC named by the caller’s verified prepare proof with $f=\mathsf{false}$. Take the signed anchor $\ell_a$ from that body. Prepare certifies that $t=\mathsf{H}_{\mathsf{TAG}}(d\,\|\,K)$ under the account’s current MAC key and that Exclude has covered its history through $a=h(\ell_a)$.

1. Authenticate the claim’s publication block as the newest block of $\ell_{\mathsf{pub}}$, at ordinal $n=h(\ell_{\mathsf{pub}})$. Verify a prefix proof from $\ell_a$ to $\ell_{\mathsf{pub}}$ and check $1\le n-a\le B$. Consensus also checks $n-a\le A$ and $A\le B$. The post-block window covers $(n-B,n]$, including all of $(a,n]$ even at the boundary $n-a=B$.
2. Open the leaf $\mathsf{H}_{\mathsf{SIGIL}}(\mathsf{H}_{\mathsf{AUTH}}(d\,\|\,t)\,\|\,R_{\mathsf{sig}}\,\|\,\mathsf{publisher})$ in that block’s sigil tree. Here $R_{\mathsf{sig}}$ is the public Schnorr nonce. Consensus verifies the Schnorr signature covering the digest and MAC and suppresses later copies of the same $(d,t)$ throughout its admissible interval, including copies with a different nonce. The occurrence list and block opening therefore identify the same accepted record by $(d,t)$ and $n$.
3. Open the window leaf for $\mathsf{nf}$ in **that same block** and follow its reverse occurrence chain as specified under [Exclusion evidence](#3-exclusion-evidence). Start at the authenticated head, pass any later same-block entries, and locate $(d,t)$ at $n$. A missing target fails. From the target’s predecessor, continue to the end of the interval. The committed links give the order even among entries bearing the same block ordinal. The target and earlier entries in that block are distinguished by traversal order; the link has no slot field.
4. Apply one of the following checks to entries strictly before the target and strictly after block $a$.

| Path | Required evidence |
| --- | --- |
| Recipient, first raw occurrence | The target is the earliest occurrence of $\mathsf{nf}$ in $(a,n]$. Its predecessor is the empty terminator or its authenticated ordinal is at most $a$. The prepared MAC is already certified. Anyone holding the prepared coin proof can complete it from this public evidence. |
| Owner, first valid occurrence | For every earlier entry $(d_j,t_j)$ in the interval prove $t_j\ne\mathsf{H}_{\mathsf{TAG}}(d_j\,\|\,K)$. Open $\mathsf{keys}_{\mathsf{cur}}=\mathsf{H}_{0x41}(\mathsf{nf}\,\|\,\mathsf{H}_{\mathsf{KEYCOMMIT}}(K))$ in the exact account state whose commitment appears in $d$, and prove $t=\mathsf{H}_{\mathsf{TAG}}(d\,\|\,K)$. Use this same $K$ across all pages. Ratchet consumes the result and the owner can supply each recipient with a finalised coin proof. |

For example, suppose a block contains three entries for the same nullifier and their MACs are invalid, valid and valid in that order. With no earlier valid entry since Genesis or the last Ratchet’s publication block, the second entry wins. A recipient holding its prepare proof sees the preceding entry and needs the owner to finish. The third entry cannot finalise even if its Schnorr signature, MAC and inclusion all verify. The [test vectors](spec/ratchet-vectors.json) exercise this case at the inclusive anchor deadline.

Later entries have no effect on the winner. Checking only the target’s inclusion leaves the validity of any earlier pair unresolved. If the public check encounters such competition, the recipient can keep the prepared coin pending until it receives a finalised coin proof. Neither the recipient nor the proof server needs $K$.

### Account transitions

[Genesis](#1-genesis) creates the initial state. An account can then [exclude valid MACs from new blocks](#2-exclude), [send coins](#3-send-outgoing-coins), [ratchet after publication](#4-ratchet), [receive coins](#5-receive-incoming-coin), or [receive deposits](#6-receive-deposit). Each entry presents its public statement, private witness and constraints in that order.

Each account transition exposes one digest, the commitment to its complete output state. Every account field is private.

Protocol parameters are verifier-supplied configuration. In particular, each recursive account, prepare or scan verification uses the same block window $B$ as its enclosing verifier and ledger. The window bounds the range certified by one authenticated snapshot. The statement tables describe the digests in addition to these fixed parameters. Root authentication remains external to the relations (see [Root authentication](#root-authentication)).

These relations produce a new account state. Genesis is the base case; every other transition verifies a predecessor proof.

<a id="genesis"></a>

#### 1. Genesis

$\mathsf{Genesis}$ requires no on-chain publication. The account may receive coins before its first finalisation.

**Public statement**

The commitment $C_\sigma=\mathsf{cm}(\sigma)$ to the complete genesis state.

**Private witness**

The genesis ledger $\ell$, current and next nullifier digests $\mathsf{nf}_0,\mathsf{nf}_1$ supplied by the client and their MAC key commitments $C_0,C_1$, and the genesis state and its commitment opening. The wallet’s key derivation is defined under [Genesis key generation](#genesis-key-generation).

**Constraints**

1. Check $B\ge1$ and $\ell.N\ge1$. Set $\sigma.\mathsf{anchor}=\sigma.\mathsf{ledgerState}=\ell$.
2. For $i=0,1$, compute $\mathsf{keys}_i=\mathsf{H}_{0x41}(\mathsf{nf}_i\,\|\,C_i)$. Set $\sigma.\mathsf{keys}_{\mathsf{cur}}=\mathsf{keys}_0$ and $\sigma.\mathsf{keys}_{\mathsf{next}}=\mathsf{keys}_1$.
3. Check $\sigma.\mathsf{id}=\mathsf{H}_{\mathsf{ID}}(\ell.\mathsf{root}\,\|\,\mathsf{nf}_0\,\|\,C_0\,\|\,\ell.N)$. The genesis ID salt is $C_0$. This check uses the same $\mathsf{nf}_0,C_0$ as the current key commitment.
4. Set the balance to zero and the received, pending and finalisations trees to their prescribed empty states.

Two valid genesis states with one ID therefore agree on the initial ledger, first nullifier and first MAC key commitment, under the binding of the hashes. Even if their proposed next keys differ, their first publications compete under one MAC verification rule. Only the winning state can install its next keys.

<a id="exclude"></a>

#### 2. Exclude

$\mathsf{Exclude}$ advances the account anchor through blocks containing no valid MAC under its current key. It checks up to three window tiles per account transition. A tile with a busy nullifier may require multiple bounded scan pages.

**Public statement**

The commitment $C_{\sigma'}=\mathsf{cm}(\sigma')$ to the complete output state.

**Private witness**

The certified input state $\sigma$ and its opening, the opening of the current key commitment $(\mathsf{nf},K)$, the target ledger $\ell$, its order against $\sigma.\mathsf{ledgerState}$ and their prefix proof, three authenticated tiles under $\ell$, and the output state and its opening.

**Constraints**

1. Open $\sigma.\mathsf{keys}_{\mathsf{cur}}=\mathsf{H}_{0x41}(\mathsf{nf}\,\|\,\mathsf{H}_{\mathsf{KEYCOMMIT}}(K))$. Let $h_0=h(\sigma.\mathsf{anchor})$. Set $\lambda=\mathsf{newer}(\sigma.\mathsf{ledgerState},\ell,b,\pi_{\mathsf{hist}})$.
2. For $j=1,2,3$, authenticate the block leaf at ordinal $h_j$ under $\ell$ and check $0\le h_j-h_{j-1}\le B$. Take its post-block window root from that leaf.
3. For each positive-length interval $(h_{j-1},h_j]$, verify either a window gap proving $\mathsf{nf}$ absent or a completed occurrence scan proving that every entry $(d_k,t_k)$ for $\mathsf{nf}$ in the interval satisfies $t_k\ne\mathsf{H}_{\mathsf{TAG}}(d_k\,\|\,K)$. Check each entry on **its own** digest, including entries with different signed anchors. Stop at the authenticated lower boundary or list terminator. An entry in the overlap at or before $h_{j-1}$ is outside this interval. A zero-length interval pads the step.
4. Require $h_3=h(\ell)$. After all intervals have been checked, set $\sigma'.\mathsf{anchor}=\ell$ and $\sigma'.\mathsf{ledgerState}=\lambda$. Preserve every other account field.

**Anchor invariant.** Let $\ell_*$ be the root where the current keys took effect, at Genesis or at the last Ratchet’s winning publication. No occurrence for $\mathsf{nf}$ strictly after block $h(\ell_*)$ and through block $h(\sigma.\mathsf{anchor})$ has a valid MAC under $K$. The account anchor is a prefix of its ledger state.

At Genesis and after each Ratchet the exclusion interval is empty and the two ledgers are equal. Exclude checks contiguous intervals, and each right endpoint’s window reaches its left endpoint. The order proof in step 1 places $\ell$ on the same chain as the input ledger state. If $\ell$ is its prefix, the old anchor is also its prefix by the input invariant and $h(\ell)\ge h_0$. Send preserves both ledgers. Receive and ReceiveDeposit preserve the anchor and use $\mathsf{newer}$ for the ledger state. These steps establish the invariant inductively.

Prepare fixes the signed anchor to that account anchor. Publish checks the remaining entries through the target, including earlier entries in its block. Thus only the first valid occurrence after Genesis or the last Ratchet’s publication block can finalise a state under the current keys. Two candidate states with the same current keys and start root agree on this winner. The winner’s $d$ binds one account state and therefore one precommitted choice of next keys. This argument covers two valid MACs in one block, distinct signed anchors and restored copies of the account.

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

$\mathsf{Ratchet}$ applies the winning publication to the exact state it committed. Its predecessor is the account’s own prepare proof with $f=\mathsf{false}$. The input state $\Sigma$ must open the commitment and match the nullifier digest and MAC in that prepared publication.

**Public statement**

The commitment $C_{\sigma'}=\mathsf{cm}(\sigma')$ to the complete output state.

**Private witness**

The input state $\Sigma$ and its opening, its prepare proof with $f=\mathsf{false}$, the opening of the current key commitment $(\mathsf{nf},K)$, the publication with its MAC and evidence for [Publish](#2-publish), the client-supplied lookahead nullifier digest and MAC key commitment, and the output state and its opening.

**Constraints**

1. Verify the prepare proof and open its digest to $(d,t,R,N)$. Require $(R,N)=(\Sigma.R,\Sigma.N)$ and $\ell_a=\Sigma.\mathsf{anchor}=\Sigma.\mathsf{ledgerState}$. Open $\Sigma.\mathsf{keys}_{\mathsf{cur}}=\mathsf{H}_{0x41}(\mathsf{nf}\,\|\,\mathsf{H}_{\mathsf{KEYCOMMIT}}(K))$. Check $d=\mathsf{H}_{\mathsf{XI}}(\mathsf{nf}\,\|\,\mathsf{cm}(\Sigma)\,\|\,\ell_a)$ and $t=\mathsf{H}_{\mathsf{TAG}}(d\,\|\,K)$.
2. Run [Publish](#2-publish) for that $(d,t)$, anchor and publication ledger $\ell_{\mathsf{pub}}$. When earlier entries exist, the owner proves their invalidity using the same key commitment opening as step 1. An incomplete scan cannot finalise.
3. Append $\mathsf{H}_{\mathsf{FIN}}(R\,\|\,\ell_{\mathsf{pub}}\,\|\,N)$ to the finalisations tree. The count must stay below $4^{D_H}$. Empty the pending tree.
4. Set $\sigma'.\mathsf{keys}_{\mathsf{cur}}=\Sigma.\mathsf{keys}_{\mathsf{next}}$. For the new client-supplied lookahead nullifier digest $\mathsf{nf}_{\rm new}$ and MAC key commitment $C_{\rm new}$, set $\sigma'.\mathsf{keys}_{\mathsf{next}}=\mathsf{H}_{0x41}(\mathsf{nf}_{\rm new}\,\|\,C_{\rm new})$.
5. Set $\sigma'.\mathsf{anchor}=\sigma'.\mathsf{ledgerState}=\ell_{\mathsf{pub}}$. Preserve the ID, balance and received set.

The publication block is the newest block of $\ell_{\mathsf{pub}}$. The exclusion interval for the keys Ratchet promotes starts strictly after that complete block.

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
| Coin | Its prepare proof, outgoing leaf, path and index, and, when $f=\mathsf{false}$, the publication block, history extension and first-raw-occurrence evidence (see [Coins](#4-coins)). |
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

$\mathsf{Prepare}$ verifies an account proof and produces a statement about a prepared publication and its MAC ($f=\mathsf{false}$) or a finalisation already recorded by Ratchet ($f=\mathsf{true}$).

**Public statement**

The digest $\mathsf{H}_{\mathsf{PREP}}(d\,\|\,t\,\|\,R\,\|\,N)$ for a prepared publication, or $\mathsf{H}_{\mathsf{FIN}}(R\,\|\,\ell_{\mathsf{pub}}\,\|\,N)$ for a recorded finalisation.

**Private witness**

The complete state $\sigma$, its commitment opening and account proof, and the choice bit $f$. The prepared branch opens the current key commitment with $(\mathsf{nf},K)$. The finalised branch opens a finalisation $\phi=(R,\ell_{\mathsf{pub}},N)$ at its index in $\sigma.\mathsf{finalisations}$.

**Constraints**

1. Verify the account proof and check the opening of the certified complete state.
2. For $f=\mathsf{false}$ require $\ell_a=\sigma.\mathsf{anchor}=\sigma.\mathsf{ledgerState}$ and open $\sigma.\mathsf{keys}_{\mathsf{cur}}=\mathsf{H}_{0x41}(\mathsf{nf}\,\|\,\mathsf{H}_{\mathsf{KEYCOMMIT}}(K))$. Compute $d=\mathsf{H}_{\mathsf{XI}}(\mathsf{nf}\,\|\,\mathsf{cm}(\sigma)\,\|\,\ell_a)$ and $t=\mathsf{H}_{\mathsf{TAG}}(d\,\|\,K)$. Expose $\mathsf{H}_{\mathsf{PREP}}(d\,\|\,t\,\|\,\sigma.R\,\|\,\sigma.N)$.
3. For $f=\mathsf{true}$, verify that $\mathsf{H}_{\mathsf{FIN}}(\phi)$ opens in $\sigma.\mathsf{finalisations}$ at an index below $F$. Expose $\mathsf{H}_{\mathsf{FIN}}(\phi)$.

The prepared branch certifies that this exact MAC is valid and the authenticated exclusion history reaches the signed anchor. It does not predict the order of future ledger entries. The wallet signs the publication under Schnorr with the MAC included. Prepare verifies the MAC with the private opening and leaves Schnorr verification to consensus. A receipt promises inclusion only.

For the finalised branch any recorded finalisation qualifies. Ratchet has already checked its winner, including any earlier invalid entries. A sender can regenerate a coin proof from its current account and the finalisation’s membership path.

Both branches expose $R,N$ to whoever holds the statement opening. One prepare proof can serve every coin in the same batch. The recipient receives its own opening at an index below $N$. In the prepared case it also receives the signed body and MAC and learns the anchor; in the finalised case it learns the publication ledger. The MAC key, balance, received set and unrelated finalisations remain private.

The pending tree holds only the coins sent since the last finalisation, and $\mathsf{Ratchet}$ empties it. So $R$ is fresh at every finalisation, and $N$ is the size of that batch, a multiple of 16, not a lifetime count. Two finalisations of one account share no leaf, so neither their roots nor their paths link them. An empty batch, $(Z_{D_P},0)$, is the same for every account and carries no coin. Within one batch, every recipient sees the same $R$ and $N$ and its own coin’s index, so recipients who compare can tell that they were paid together, in one finalisation, and each learns the batch’s size. A path shows other leaves only as hashes, so it reveals no other coin’s seed, recipient or value. A filler’s seed is chosen like a payment’s, so a path does not show which sibling slots hold fillers. A delivery with $f=\mathsf{true}$ names the same finalisation, so it links to its batch in the same way. A sender that wants groups of recipients unlinked gives each group its own finalisation.

<a id="publication-proofs"></a>

#### 2. Publication proofs

The public inclusion evidence for an ordinary sigil consists of:

* the body opening $(\mathsf{nf},\mathsf{cm},\ell_a)$, its digest $d$ and MAC $t$;
* the sigil-tree opening for $\mathsf{H}_{\mathsf{SIGIL}}(\mathsf{H}_{\mathsf{AUTH}}(d\,\|\,t)\,\|\,R_{\mathsf{sig}}\,\|\,\mathsf{publisher})$ at its accepted position;
* the publication block’s opening as the newest leaf of $\ell_{\mathsf{pub}}$, and the history proof from $\ell_a$ to $\ell_{\mathsf{pub}}$.

An inclusion proof authenticates where the pair appeared. A proof of its order additionally opens the window in that same block. The first-raw-occurrence path uses public data throughout. On the owner path, the published records are also public, and the comparisons with the committed key are private relation checks. [Publish](#2-publish) specifies both paths. Neither the Schnorr response nor the MAC key is required to open the sigil-tree leaf.

A proof request can identify the semantic publication by $(d,t)$ and specify the anchor or publication root. A lookup by nullifier can return several different occurrences. A server’s choice of record or prefix cannot establish firstness. The caller authenticates the endpoint, list and target. A pending recipient with a contested target can complete when the owner supplies a finalised coin proof.

<a id="exclusion-proofs"></a>

#### 3. Exclusion evidence

A window tile at L2 ordinal $h$ authenticates exactly the accepted occurrences in $(h-B,h]$. Authenticate the tile’s block leaf and its ordinal under the required endpoint ledger, then take its window root from that block leaf.

* **Absent key.** Open $\mathsf{H}_{\mathsf{WINDOW}}(k\,\|\,k^+\,\|\,u)$ at its indexed-tree position and verify $k<\mathsf{nf}<k^+$. The predecessor’s own head $u$ belongs to this leaf. This single gap proves absence throughout the tile.
* **Present key.** Open $\mathsf{H}_{\mathsf{WINDOW}}(\mathsf{nf}\,\|\,k^+\,\|\,u)$ at its indexed-tree position. Starting with cursor $u$, open each nonempty cursor to $\mathsf{H}_{\mathsf{OCC}}(p\,\|\,d_j\,\|\,t_j\,\|\,h_j)$ and replace it with $p$. Each link was prepended in accepted order, so the head is newest, ordinals are nonincreasing along the chain, and links with equal ordinals are in reverse accepted order. The L2 ordinal is encoded as specified in the [hash definitions](#hashes). The empty terminator is $0^{32}$.

For a requested subinterval $(l,h]$ of a tile, require $0\le h-l\le B$. Authenticate each link used, including any opened boundary link. The scan is complete at the zero cursor or upon opening a link at ordinal $\le l$. Test every in-range MAC against its own digest in Exclude; in Publish, follow its target and order checks. A witness cannot declare the list exhausted at a nonzero cursor without opening that boundary. A block just before the requested interval can also be outside the tile: in that case the tile’s authenticated list simply ends.

**Bounded continuation.** A page opens a bounded number of consecutive links. The first page sets its cursor to the head in the proven tile. Publish starts in the seeking phase with the target unseen. Only opening the target pair at its claimed ordinal moves the scan to the phase that checks earlier entries. Reaching an older block, the empty cursor or the lower boundary while still seeking fails.

Every later page verifies its predecessor’s continuation and starts at that predecessor’s exact output cursor. Bind the operation and branch, protocol configuration, input statement, nullifier, upper ledger and authenticated tile, lower bound, and, for Publish, the target pair, target block and current scan phase (seeking the target or checking older entries). On the recipient’s public Publish path, the verified Prepare statement fixes the target digest, which binds the account commitment, nullifier and anchor. Those public values suffice on every page. In Exclude and owner Publish, every page also binds the same current key commitment and private opening through the input account state. Page state records whether the target has been found and whether all comparisons required so far have passed. Every nonterminal page must advance its cursor. The enclosing relation requires a completed scan with the appropriate terminal condition. Publish additionally requires that the scan found the target. Only then can the account advance its anchor or a verifier establish the winner.

**Open design question.** How many occurrence links may an Exclude or Publish page open, and how should it encode the continuation that the next page verifies? Measure prover cost and witness size when many entries share one nullifier before fixing the limit.

A long Exclude range composes tiles in ascending endpoint order. Within each tile the scan proceeds in the reverse direction from its authenticated head. This lets the usual absent-key case cost one gap opening per tile and lets a present key require as many bounded pages as there are relevant occurrences. Pruning or an unavailable page can delay completion. Neither supplies evidence of absence.

<a id="coin-proofs"></a>

#### 4. Coins

A **coin proof** gives the recipient one outgoing leaf, its index and Merkle path in the pending tree named by a prepare proof, and the evidence specific to that prepare branch. A prepared coin proof may be delivered before publication. It can be credited only after its first-raw-occurrence evidence is complete or after the owner supplies a finalised coin proof. The receipt is separate evidence of a promise of inclusion.

**Coin-proof encoding.** Use the existing [standard bincode encoding](protocol.md#bincode-values) and its two outer variants, `Coin = 0` and `Pending = 1`. A pending proof uses `Pending` and carries the signed sigil and its inclusion receipt when available. Both completed proofs use `Coin`. A receiver-completed proof uses the existing `Sigil = 0` prepare-statement variant, now carrying the MAC, and attaches publication evidence establishing the first raw occurrence after the anchor. An owner-finalised proof uses `Finalised = 1` and omits the publication evidence. The outgoing coin and its pending-tree opening keep their existing encoding. A v24 inclusion path by itself cannot establish publication order under this revision.

For ordinary courier attribution, hash the standard bincode re-encoding of the sender-supplied coin-proof value, including its outer variant tag, with the protocol’s untagged byte-string hash. A recipient verifies attribution on that value before attaching any locally obtained evidence. For attribution that also covers a sender card, hash the bincode-encoded pair of that same digest and the encoded card text. [Courier messages](#courier-messages)

<a id="finalised-account-coin-proof"></a>

**Account coin.** To check the coin $(\mathsf{seed},\mathsf{recipient},\mathsf{value})$:

1. Verify $\pi_{\mathsf{prep}}$ and open its certified statement. Take $R,N$ from that opening.
2. Verify that $\mathsf{H}_{\mathsf{OUT\_COIN}}(\mathsf{seed}\,\|\,\mathsf{recipient}\,\|\,\mathsf{value})$ opens under $R$ at index $i<N$.
3. For $f=\mathsf{false}$, the statement gives $(d,t,R,N)$. Open $d$ to its nullifier, account commitment and anchor. Execute the public [Publish](#2-publish) path, including evidence that the target is the first raw occurrence after that anchor. On success the coin’s time is $\ell_{\mathsf{pub}}$. If this check cannot establish firstness, keep the candidate unresolved.
4. For $f=\mathsf{true}$, the statement gives $(R,\ell_{\mathsf{pub}},N)$. The coin’s time is $\ell_{\mathsf{pub}}$. The sender’s Ratchet established first-valid publication when it recorded the finalisation.

Receive enforces the coin checks inside the receiving account proof. Before crediting a coin on either branch, a wallet must authenticate the coin’s publication ledger on its own network, directly by a validator attestation or by a verified prefix of an attested ledger. A bridge checks that ledger against the canonical history its own full node computed. This external check is specified in [Root authentication](#root-authentication). All coins in a winning batch share $R,N$ and their publication time. Each still needs its own membership path. A finalised coin proof can also be used in the uncontested case; the receiver checks the same coin ID on either path.

<a id="deposit-coin-proof"></a>

**Deposit coin.** The deposit account has no account proof and so no prepare proof. $\mathsf{ReceiveDeposit}$ checks a deposit coin from public data instead, with the deposit sigil’s publication:

| Field | Meaning |
| --- | --- |
| $\ell$ | Ledger preceding the deposit block. |
| $(R,N)$ | The deposit tree: the block’s deposit coins in consensus order. |
| $i$ | Zero-based index of the deposit coin. |
| $\ell_{\mathsf{pub}}$, $\Pi_{\mathsf{pub}}$ | Publication ledger and the deposit sigil’s publication proof. |

1. Compute $\mathsf{nf}_{\mathsf{dep}}(\ell)$, $\Sigma_{\mathsf{dep}}$ and $\xi_{\mathsf{dep}}$ from $\ell$ and $(R,N)$, as given under the [deposit account](#deposit-account) and [deposit sigil](#deposit-sigil).
2. Verify that $\Pi_{\mathsf{pub}}$ places the consensus-defined [unsigned deposit leaf](#deposit-sigil) for $\xi_{\mathsf{dep}}$ in the $\mathsf{sigilRoot}$ at height $h(\ell_{\mathsf{pub}})$, the newest block of $\ell_{\mathsf{pub}}$.
3. Verify that the coin’s outgoing leaf opens at index $i<N$ under $R$.
4. Constrain $0\le\mathsf{value}\le\mathsf{MAX\_MONEY}$. A Bitcoin output cannot exceed $\mathsf{MAX\_MONEY}$, which is no lower than Bitcoin’s own limit on an output’s value, so this always holds for a real deposit and no deposit is made unreceivable by it.
5. The coin’s time is $\ell_{\mathsf{pub}}$.

ReceiveDeposit relies on the deposit leaf inserted by consensus, directly from the L1 block or, for the genesis deposit, from network configuration. Under collision resistance, the committed deposit sigil digest binds the preceding ledger $\ell$ and the ordered tree $(R,N)$. A different ledger or tree yields a different digest. The [deposit sigil](#deposit-sigil) has its own unsigned leaf, so checking it requires only its publication and the coin’s membership evidence.

> **Soundness note.** The commitment is binding and the blinding is fixed. A deposit tree other than the one consensus extracted from L1 therefore yields a different $\mathsf{cm}(\Sigma_{\mathsf{dep}})$, hence a sigil in no $\mathsf{sigilRoot}$. The check shows that the coin is one of the deposits consensus recorded for that block, and nothing more. Whether consensus extracted L1 faithfully is the audit described under the [deposit flow](#deposit-flow).

## Operation

[Architecture](#architecture) assigns the protocol’s responsibilities to nodes and trusted parties. The [wallet rules](#wallet) describe client behaviour outside the circuits, and [security considerations](#security-considerations) collect the resulting trust and privacy assumptions.

### Architecture

The [consensus layers](#consensus-layers) divide responsibility between Shielded CSV, Bitcoin, the bridge and the DA layer. The following sections distinguish [nodes](#nodes), whose responses clients verify, from [trusted parties](#trusted-parties), whose keys and behaviour the protocol relies on.

#### Consensus layers

| Component             | Responsibility                                                                             |
| --------------------- | ------------------------------------------------------------------------------------------ |
| Shielded CSV consensus | Verify public admission signatures and anchors, suppress exact semantic replays, insert deposit sigils, and commit the ordered occurrences for every nullifier |
| Multisig bridge       | Hold BTC deposited to $\mathsf{BRIDGE\_SCRIPT}$ and pay withdrawals (see [Bridge](#bridge))              |
| L1 Bitcoin            | Hold the native BTC backing asset and carry deposit transactions                           |
| DA layer              | Carry published sigil bundles, or under validator sequencing the validator’s L2 blocks; L1 Bitcoin is also the DA layer, and the initial demo uses Mutinynet |

#### Nodes

A [light client](#light-client) keeps private wallet state and verifies proofs, while a [full node](#full-node) derives the ledger from the DA layer. A [vRPC](#verifiable-rpc-vrpc) serves historical proofs, and an [archival node](#archival-node) retains the data needed for older ones. These roles differ in how much history they store and verify.

Anyone may run these nodes. Proof verification protects their clients against incorrect responses. Their willingness to serve data affects availability.

<a id="light-client"></a>

**Light client**

The light client maintains the user’s plaintext account state, proofs, and local accumulator data.

It obtains ordered occurrence evidence and sigil inclusion paths from vRPC or archival services, checks completeness against authenticated ledger roots, and verifies coin proofs. A spending wallet uses its private MAC key to classify occurrences when proving Exclude and Publish.

<a id="full-node"></a>

**Full node**

A full node reads the DA layer and independently enforces the public consensus rules. It verifies the Schnorr admission signature covering the unsigned body digest $d$ and its MAC $t$, the sigil anchor’s freshness, and the carrier authentication required by its sequencing mode. In consensus order it keeps the first admissible occurrence of each exact $(d,t)$ and accepts distinct occurrences under the same nullifier, including in one block. An inadmissible copy reserves no position. The public Schnorr nonce, response and publisher do not distinguish copies of one $(d,t)$. The node commits the ordered lists and block inclusion positions and, where supported, recomputes each deposit sigil directly from L1. Deposit sigils follow their own publicly derived rule.

Under validator sequencing, it applies the L2 blocks the DA layer carries in batches, in height order. It authenticates the entire batch as specified in [Consensus rules](#consensus-rules), rejects a block whose sigils do not produce the root it carries, and ignores bundles posted outside batches. It cannot check an L2 block that L1 does not yet carry.

It maintains the ledger accumulator and recent validation state. Historical proof-serving data may be pruned.

<a id="verifiable-rpc-vrpc"></a>

**Verifiable RPC (vRPC)**

A vRPC or archive can relay the saved validator attestation with its proof response. The client verifies it against the validator public key pinned for that ledger. Repeated requests for an attested root reuse the signed bytes, including for historical roots. Merkle paths and occurrence pages require no service signature.

For publication, a client requests the exact pair $(d,t)$. The vRPC supplies its Merkle path in the block’s sigil tree and the block’s path in ledger history. These paths establish inclusion. The order check also needs the window from that block.

For a nullifier absent from a window, a Merkle path to the gap containing it proves absence. For a present nullifier, a Merkle path opens the leaf containing its list head. The vRPC then serves the links needed to trace that head back to the requested lower bound or the empty head. Each link opens to the previous head, sigil digest, MAC and L2 block ordinal. A long list can be served in pages. A client verifies that each page starts at the preceding page’s authenticated cursor. The owner’s wallet checks the MACs with its private key.

A vRPC can prune historical proof data according to its retention policy. To serve a window it must retain or reconstruct the ordered entries as well as the Merkle paths. An older root still commits to that window after pruning. A client can request its openings from an archive or reconstruct them from available DA. A missing response cannot establish absence. For a receipt, the deadline window covers the entire admission interval because $A\le B$.

<a id="archival-node"></a>

**Archival node**

An archival node retains the occurrence data, order, authenticated list and block openings, and historical roots required to reconstruct older range evidence. A client whose service pruned an interval can obtain it from an archive or reconstruct it from available DA.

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

Under validator sequencing the validator is also the admitting party (see [Inclusion receipts](#inclusion-receipts)) and sequencer. It admits distinct $(d,t)$ even for the same nullifier and signs inclusion-only receipts under its validator service ID. It uses the protocol’s order within each block, signs at most one block per $T_{\mathsf{L2}}$, and binds its resulting root and the network identity. It posts blocks to the DA layer in batches in height order and reposts a lost batch. It is also the publisher, so the ledger attributes each accepted entry to its stable service ID. It never receives the owner’s MAC key.

<a id="publisher"></a>

**Publisher**

Publishers aggregate the BIP340 admission signatures on $(d,t)$ using BIP 458. Under L1 sequencing each signed bundle carries the candidate MACs, public Schnorr nonces and one response scalar over the complete canonical list. Under validator sequencing each validator-signed block commits its ordered candidates and MACs, and each batch carries a single response over all candidates in its blocks in order. An invalid aggregate disqualifies the entire carrier. Anyone holding the original account signatures and signed blocks can regroup consecutive blocks into valid batches by recomputing the shared account aggregate. The per-block validator signature continues to bind its contents and ordinal. The block inclusion leaf binds the semantic sigil $(d,t)$ and its carrier-specific metadata. A [receipt](#receipt) names the same semantic pair under the issuer’s stable service ID. A wallet matches an on-chain entry by $(d,t)$ even when another valid Schnorr encoding or another admissible carrier published it first. The [sigil bundle](#sigil-bundle) specifies this draft’s fields and canonical ordering. The implementation’s [bundle](protocol.md#what-a-client-posts) and [batch](protocol.md#batches) encodings document the existing wire version.

Under L1 sequencing the publisher durably records each admitted pair, signs its inclusion receipt and signs the resulting bundles with its separate bundle key. Under validator sequencing the publisher submits to the validator, which signs the receipt, block and root and handles DA publication. Both parties check the public anchor, capacity and signature rules. They can admit distinct $(d,t)$ under one nullifier without knowing which MAC is valid. Exact semantic copies may share one queue entry and one eventual inclusion. A retry of the same pair returns the stored receipt, including after a restart. The issuer signs the semantic pair irrespective of which valid Schnorr encoding the client submitted.

Under L1 sequencing the publisher accounts for all outstanding bundles that can still add a block and ensures every live receipt remains publishable in any landing order. Before issuing a receipt it reserves enough signing leaves and DA capacity to publish the outstanding entries. A bundle whose sigils have all expired adds no L2 block. The publisher durably stores the signed bundle before posting and rebroadcasts the identical bytes on retry. Changing the response or groups changes the signed message and consumes a fresh signing leaf.

In the initial iteration, the publisher and validator are the same party.

<a id="bridge"></a>

**Bridge**

The bridge is a multisig of several signers holding the BTC paid to $\mathsf{BRIDGE\_SCRIPT}$. Like the deposit account, it is a public counterparty with no Shielded CSV account. It never executes $\mathsf{Receive}$ and publishes no sigil. It runs a full node and pays a withdrawal (see [Withdrawal flow](#withdrawal-flow)) only if:

* $s$ is of a type in $\mathsf{WITHDRAWAL\_SCRIPTS}$ and $v\ge\mathsf{MIN\_WITHDRAWAL}$;
* the withdrawal coin passes the settled-coin checks against a root its full node computed. The bridge also checks that the recipient field in that leaf is the withdrawal commitment to $s$ under salt $r$. A prepared coin needs its certified $(d,t)$ included as the first raw occurrence after its anchor, with complete prefix evidence. If earlier occurrences exist, the bridge waits for a coin proof from the owner’s recorded finalisation. Its acknowledgement or the mere landing of $(d,t)$ authorises no payout, and
* the L1 block carrying the winning sigil, or carrying the batch containing its L2 block under validator sequencing, has $D$ confirmations, $D$ being the bridge’s choice. The receipt and L2 inclusion alone do not meet this depth requirement.

It records a withdrawal key durably before any signer signs the payout, and every signer checks the paid set independently. A payout the L1 loses is broadcast again unchanged, never rebuilt.

Once checked, the coin shows that $v$ was debited in a published valid transition the sender cannot replace. The opening shows that the leaf commits to $s$.

The payout’s withdrawal key does not link to the ledger. Anyone can check from L1 alone that no key is paid twice and that bridge outflow never exceeds inflow.

Withdrawals cannot be refunded, so users trust the bridge both to hold deposits and to pay withdrawals. The acknowledgement and the coin attribute a failure to pay, but this version defines no penalty. A BitVM bridge would verify the same claim (see [Future work](#future-work)).

The bridge has two deployment parameters:

* $\mathsf{WITHDRAWAL\_SCRIPTS}$: The L1 output script types the bridge pays withdrawals to, fixed per deployment: standard types the L1 relays.
* $\mathsf{MIN\_WITHDRAWAL}$: The minimum value of a withdrawal coin, fixed per deployment, above the dust limit of every type in $\mathsf{WITHDRAWAL\_SCRIPTS}$ plus the bridge’s fee.

### Wallet

[Genesis key generation](#genesis-key-generation) covers the account’s keys and ID salt. [Mailbox keys](#mailbox-keys) covers how addresses and their keys are derived and used, and [Courier messages](#courier-messages) how wallets exchange encrypted messages through couriers. [Deposits](#deposits) covers address privacy, discovery and recovery. [Withdrawals](#withdrawals) covers payout scripts, claim openings and bridge acknowledgements. [Signing and retries](#signing-and-retries) explains when the wallet may retransmit or replace a candidate sigil. These are client responsibilities in addition to the proof constraints.

The wallet holds the plaintext account state and constructs the private witnesses for the relations. Key generation, retry scheduling, storage and transport are wallet responsibilities. The relations enforce the bindings of these keys and of the ledger evidence.

#### Genesis key generation

The index $i$ counts completed Ratchets. At Genesis $K_0$ is current. The first Ratchet promotes the precommitted $K_1$ to current and commits to $K_2$ as next. The wallet’s deterministic key schedule uses the seed and the bound genesis ledger of that account. Let $L_0$ be the 32-byte bound root of that ledger. The Schnorr key is BIP32 child $i$ of the publication master derived from the seed and the same bound genesis ledger. A wallet uses a fresh publication key and MAC key at each index. Restoring the same seed at the same genesis ledger reconstructs the same account. The MAC key is the unproven domain-separated hash of $\mathsf{seed}\,\|\, L_0\,\|\, i_{\rm le32}$ under label $0x31$ ($\mathsf{KEYGEN}$). This label separates MAC key derivation from the Schnorr key schedule. A wallet derives each $K_i$ directly. Exposure of one Schnorr secret, one MAC key, or the account-ID salt gives no derivation path to another MAC key under these assumptions.

For each slot the wallet constructs $C_i=\mathsf{H}_{\mathsf{KEYCOMMIT}}(K_i)$ and $\mathsf{keys}_i=\mathsf{H}_{0x41}(\mathsf{nf}_i,C_i)$, where $\mathsf{nf}_i$ is the digest of its x-only Schnorr key. Genesis binds the initial nullifier and MAC key commitment in the ID. The previous committed state fixes the keys that Ratchet promotes. The ID salt is $C_0$. Opening the ID reveals this commitment. Prepare and the private MAC checks open it with $K_0$ while the Genesis keys are current. The circuits open commitments to verify that the MAC uses the committed key. They never receive the recovery seed or have to prove its key-generation schedule. The wallet retains its genesis reference, Ratchet count, account proof and pending signed state across restarts. It regenerates the keys at each index from the seed, original ledger and index without exporting it to a recipient, vRPC, publisher or bridge.

#### Mailbox keys

The wallet derives the secret mailbox key $q$ and blinding randomness $r$ from its seed and address index under separate hash domains. $Q$ is the BIP340 x-only public key of $q$. Seed recovery for the same account restores both derivations. Distinct accounts using the same seed and index repeat $Q$ and $r$, even across deployments. Their different account IDs produce different blinded IDs and mailboxes. Anyone comparing their mailbox openings can link them by the repeated $Q$. The wallet never uses a mailbox key as a publication key.

One key serves two purposes, under distinct domain separation: BIP340 signatures, and elliptic-curve Diffie–Hellman (ECDH) whose output is the $x$-coordinate of the shared point, the same for either point with that $x$-coordinate. No circuit enforces either use; both are wallet and service rules.

A party verifying a signature or encrypting to an address learns its mailbox opening $(Q,b)$. The blinded ID $b$ hides the account ID, and $Q$ is visible for comparison with other openings. A signature under $Q$ is transferable evidence that the holder of the mailbox key signed. $b$ is not secret: anyone can form the mailbox $\mathsf{H}_{\mathsf{addr}}(Q',b)$ for a key $Q'$ of their own. A coin paid through such an opening still pays $b$, which only its owner can receive, but its coin proof goes to the holder of $Q'$. A wallet therefore collects only from the mailboxes it issued, and credits a coin only to an address $b$ it issued.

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

#### Courier messages

Everything a wallet sends through a courier is a **courier message**: an introduction, a coin proof (which may carry a **note** from its payer, at most 2048 bytes and opaque to the wallet, which the payee keeps with the coin: what a service paid this way, such as the Lightning payout service, needs to know about the payment; where the payee's request carries its account identity, the coin's recipient may instead be derived from the note, as $\mathsf{H}_{\mathsf{bid}}(\mathsf{id},r)$ with $r$ a domain-separated hash of the exact note bytes, which the payee opens with those bytes), a payment request, the cancellation or decline of a request, a contact update, or a rotation acknowledgement. Each message is encrypted with HPKE ([RFC 9180](https://www.rfc-editor.org/rfc/rfc9180)) to the mailbox key $Q_R$ of the recipient’s address $b_R$, and posted to that address’s mailbox $\mathsf{mailbox}_R=\mathsf{H}_{\mathsf{addr}}(Q_R,b_R)$ as

$$
\mathsf{enc}\,\|\,\mathsf{ct},
$$

the HPKE encapsulated key and ciphertext of a single-shot seal. The message’s kind, sender and contents are inside $\mathsf{ct}$; the courier sees only its size, which can reveal its kind. The cipher suite is the one Bitcoin applications already use, for instance BIP 77’s asynchronous Payjoin, and that the `bitcoin-hpke` library implements:

* KEM: DHKEM(secp256k1, HKDF-SHA256), as specified in [draft-wahby-cfrg-hpke-kem-secp256k1](https://datatracker.ietf.org/doc/draft-wahby-cfrg-hpke-kem-secp256k1/); KDF: HKDF-SHA256; AEAD: ChaCha20-Poly1305.
* An x-only key such as $Q_R$ or $Q_S$ stands for the point with even $y$, as in BIP340, and its secret is negated where needed to match.
* $\mathsf{info}=\mathsf{H}_{\mathsf{env}}(\mathsf{hrp}\,\|\,\mathsf{version}\,\|\,\mathsf{purpose}\,\|\,\mathsf{mailbox}_R)$, where $\mathsf{hrp}$ is the network’s request prefix, length-prefixed, $\mathsf{version}$ the byte `0` for this specification, and $\mathsf{purpose}$ the byte `0` for a courier message, `1` for a courier’s list response, or `2` for coin proof attribution; the associated data is empty. HPKE itself binds the mode, $\mathsf{enc}$, and the recipient’s and, in authenticated mode, the sender’s public keys.

The suite is not key-committing, and need not be: a recipient opens a mailbox’s messages only under that address’s mailbox key and, as senders, the card keys of the one contact the mailbox is kept for (see below).

There are two modes:

* **Base mode** seals introductions (which carry their own authentication, below), coin proofs and courier list responses to the recipient. Only the recipient can decrypt the envelope, which names no sender.
* **Authenticated mode** seals contact control messages and the optional attribution inside a coin proof. The sender uses its current card for contact control messages, its public card for accepting an introduction, or the card being replaced for announcing a rotation. For coin proof attribution it uses the last card the peer acknowledged, so a payment can be attributed even if it arrives before the rotation update. The recipient opens control messages only on a mailbox kept for that contact, under its current card key, with the exact-rotation replay exception below. The recipient may verify coin proof attribution under the contact’s current and earlier card keys. It tries no contact key on a mailbox kept for someone else. HPKE authentication provides no transferable evidence of the sender, though signed requests and cards inside an envelope remain verifiable independently.

The outer envelope does not carry its mode. A wallet first tries base mode, then checks contact authentication only where the mailbox has a contact assignment. The courier can infer relationships from mailbox use, message sizes and network origins.

Leaking a sender’s key reveals none of the messages it sent, since the ephemeral key behind each $\mathsf{enc}$ is discarded. A card key is also the key its owner receives under, so its leak reveals what the contact sent to that card, and lets its holder forge messages to that card and move the relationship to a card of its own with a contact update; the owner then has to introduce itself again. Every key derives from the seed, so a leaked seed reveals every message the wallet received.

**Direct coin-proof files.** A detached encrypted coin proof in this protocol version uses the ASCII prefix `glass-coin-proof-v2:` followed by lowercase hexadecimal for `salt ‖ selector ‖ enc ‖ ct`. Imports also accept one trailing LF or CRLF. The file salt is 16 fresh random bytes. The selector is the 32-byte BIP340 tagged SHA-256 hash under `scsv/direct-selector/v2` of the 32-byte deployment `NetworkId`, the recipient’s 32-byte mailbox and the file salt, in that order. The receiver checks selectors for its issued mailboxes on this network. An observer who already knows a mailbox can test it. The salt prevents the selector from becoming a stable mailbox identifier. The file size and prefix remain visible.

The plaintext uses the courier coin-proof message encoding. The outer base-mode HPKE `info` has the network, mailbox and salt preimage above under `scsv/direct-coin-proof/v2`. Optional inner attribution uses `scsv/direct-attribution/v2` and the ordinary hash of the encoded coin proof. The receiver requires the coin to pay the address of the mailbox that opened the envelope, then runs the usual coin checks. The direct-file transport limits `enc ‖ ct` to 512 KiB. This limit does not set a maximum number of occurrences an owner must classify. A sender can deliver a finalised coin proof once it has ratcheted, without embedding the earlier occurrence history in the file. This draft changes the detached-file version and domains. Existing deployed v1 files use their original codec.

The messages are:

* **Introduction:** to a public card, sealed in base mode: the sender’s card for the recipient, optionally a signed request it asks the recipient to pay, and an attribution: a separate authenticated HPKE seal with purpose `2`, under the key of the card the introduction carries, whose plaintext is the protocol byte-string hash of the wire-encoded card and request. The recipient accepts an introduction only if the attribution opens under that card’s key, so a request is provably from whoever holds the card it carries and nobody can attach a request to another’s card; this shows possession of the card’s key, not who the holder is. The wire encoding of `Introduction` is the card text, an optional request text and the attribution bytes. The courier sees only the envelope. A sender can thus ask someone who has not accepted it, with the request inside its introduction; adding a contact alone sends nothing. Until the recipient accepts, the request is one from that card’s holder and not from a contact; accepting makes it a request from the new contact. The recipient’s user decides whether to add the contact, and accepts with a contact update to the card the introduction carried, authenticated under the public card the introduction was sent to and carrying the card the wallet now keeps for the introducer. The introducer applies it as that contact’s first update.
* **Carded coin proof:** a coin proof from a payer that chooses to share a card (off by default, and only to a payee that is no contact): the coin proof, the payer’s card for the payee, and an attribution as for an introduction, a separate authenticated HPKE seal with purpose `2` under the key of that card whose plaintext is the protocol byte-string hash of the pair (hash of the wire-encoded coin proof, card text). The recipient credits the coin once it settles, as for any coin proof, and keeps the card only if the attribution opens under that card’s key, so a card is never attached by someone who does not hold its key; this shows possession of the card’s key, not identity. The card’s address takes introductions like a public card, so the payee can add the payer as a contact and ask it for a payment.
* **Coin proof:** the prepared coin data described under [Coins](#4-coins), with a receipt if available, or a coin proof with verified first-occurrence evidence, or a finalised coin proof with $f=\mathsf{true}$. The outer coin-proof message is sealed to the receiving mailbox in base mode. Optional attribution adds a separate authenticated HPKE seal with purpose `2` over the hash of the exact encoded coin proof. After checking the issued recipient address, a wallet can process the proof without any matching contact assignment. It credits the coin only when the settlement checks succeed. Inner attribution identifies a contact independently of settlement.

* **Request:** a signed [payment request](#invoices-and-payment-requests), authenticated, from one contact to another.
* **Request cancellation:** names the request hash of a request its sender sent earlier, which the recipient then no longer offers to pay. A wallet keeps the request hashes of requests it has paid, dismissed or seen cancelled, and ignores a request that arrives again, such as a copy the courier posts twice; a payee that wants paying again sends a new request, with a new nonce.
* **Request decline:** names the request hash of a request the recipient sent the sender, which the sender dismissed; the requester shows it as declined, never paid. A requester accepts it only for a request it sent that contact, and a request already paid or cancelled stays so.
* **Contact update:** the sender’s card for the recipient, including its courier if it names one, authenticated under the sender’s current card, and the time it was sent, in seconds, later than that of any update the sender sent that recipient before. An update that only changes the courier keeps the card; the sender moves to a card on a fresh address only when its user asks, for instance after a key leak. The recipient applies an update whose time is later than that of the last one it applied, and one carrying a new card makes that card current. Older updates and exact replays do not change the card. A card naming no courier tells the recipient to pay the sender by handing the coin over directly and to send it no courier messages, until a later update names a courier; the sender still receives the recipient’s messages, at the courier of the recipient’s card. Its user sees the change in the activity and may also edit a contact by hand. The wallet keeps earlier card keys for coin-proof attribution and keeps collecting its earlier card mailboxes. A restored wallet sends each contact a fresh update. If its backup predates an acknowledged rotation, the contact may already require a key the restored wallet no longer associates with that relationship. A fresh introduction can establish a new relationship.
* **Card rotation acknowledgement:** after durably applying a new card for an established contact, the recipient sends the new card's mailbox $\mathsf{H}_{\mathsf{addr}}(Q,b)$, not its address $b$, and the update time to the new mailbox in authenticated mode. The rotating wallet saves the new mailbox and exact update before sending. It retries until it records a matching acknowledgement, or receives a payment request, cancellation or decline authenticated by the peer at the new mailbox. The wallet keeps polling the previously advertised and pending routes during the exchange. It can advertise a replacement courier while waiting for confirmation. A repeated update under the previous card key can elicit another acknowledgement at the current courier only if it matches the last applied rotation exactly. Both peers need a courier for the exchange.

#### Deposits

A deposit is credited by whoever owns the address in its $\mathsf{OP\_RETURN}$, so a wallet is involved on the receiving side even when the depositor is a plain L1 wallet. A deposit output with a malformed $\mathsf{OP\_RETURN}$, or naming an address nobody owns, is unrecoverable. A wallet that is itself the depositor constructs the deposit transaction rather than handing the user a bridge address to pay.

A deposit is public on L1, as in any transparent-to-shielded transfer. The receiving wallet therefore hands out a fresh diversified address for every expected deposit and never reuses it in an ordinary invoice. It discovers deposits by watching L1 for $\mathsf{BRIDGE\_SCRIPT}$ outputs naming its addresses, scans for them on recovery from seed, and checks the deposit coin itself.

#### Withdrawals

A paid withdrawal is public on L1. The wallet uses a fresh salt and a script it will not reuse. Before $\mathsf{Send}$, it checks the bridge’s conditions on $s$ and $v$ (see [Bridge](#bridge)); a coin that violates them is spent but unpayable. The wallet retains the opening with the leaf because it cannot derive it from the seed.

Once it has the receipt, the wallet sends the withdrawal claim to the bridge and verifies the [acknowledgement](#bridge-acknowledgement) against the withdrawal key and the bridge acknowledgement public key stored with that withdrawal. If earlier occurrences prevent the bridge from settling on public evidence, the wallet sends the finalised coin proof after Ratchet. The wallet reports a valid acknowledgement separately from payout, and reports the withdrawal as paid once an L1 transaction carrying the withdrawal key pays $s$.

#### Signing and retries

Before signing, the wallet proves Exclude up to its chosen authenticated anchor $\ell_a$. It opens the current MAC key commitment and checks every occurrence in the newly covered interval. It then prepares a sigil naming exactly that anchor, derives its MAC and signs $(d,t)$. A fresh anchor permits publication in blocks $a+1$ through $a+A$, inclusive. The wallet keeps one live candidate of its own per current nullifier and persists the exact signed state and outstanding coins before submission. Other parties can post additional candidates with the same nullifier.

**Unsigned recovery.** The current wallet can roll back an interrupted payment or withdrawal if the attempt record remains and the only changes to the account apart from ledger catch-up are the attempt’s unsigned sends. It restores the saved account state and proof, removing those transfers and their coins, including the withdrawal record if present. An attempt that returned with its coin still in the wallet can be continued by publishing it.

**Signed sigils.** A retry while the wallet’s own candidate remains live uses the identical signed bytes. To abandon the old signed state and sign a replacement, the wallet needs two facts on one authenticated chain. First, the old anchor has expired and the exact $(d,t)$ was absent throughout its entire admissible interval $(a,a+A]$. Second, starting from the account proof used for the old preparation, Exclude has established no **valid MAC** under the current key from that account anchor through the **new** signing anchor. These checks serve different purposes. An unrelated entry can appear during either interval. A mempool report, a pruned lookup, a submission error, or a different entry at the old nullifier proves neither fact.

If the old tuple landed, the wallet finds it by its semantic identity and checks the complete ordered prefix up to its position. The public check succeeds when the prepared target occupies the first raw position for its nullifier after its anchor. If earlier occurrences exist, the owner proves their MACs invalid using $K_i$ and proves its own MAC valid before applying Ratchet. An earlier valid occurrence wins. Missing, unauthenticated or incomplete evidence leaves the signed state pending, including when the tuple landed behind an unclassified occurrence. The wallet keeps that state and fetches the evidence or a proof for the winning state it can open. It may sign a replacement only after both replacement conditions hold. For a replacement, the wallet discards the old candidate and its receipt, preserves every original outgoing coin and debit, and saves the new signed state before submitting it. It gives each affected recipient an updated prepared coin proof. For a withdrawal it retries the bridge claim for the same coin and withdrawal key.

#### Confirmations

A wallet derives the issuer ID from the receipt public key pinned for the sigil’s anchor and sequencing mode. It verifies the signature on that ID and the exact prepared $(d,t)$. It also authenticates the sigil’s anchor on its own network to establish the promised interval. A receipt records the promise to include $(d,t)$ by its deadline. A block inclusion records where that tuple landed. The wallet tracks both separately from settlement and can settle a coin whose receipt was lost.

A recipient checks that the coin is new and pays one of its issued addresses (the mailbox address for a courier delivery). It verifies Prepare for the supplied branch and opens the coin’s leaf at an index below its certified count. For a prepared sigil, Prepare binds the tree to the sigil digest and MAC, and the recipient checks any inclusion receipt. For a recorded finalisation, Prepare binds the tree and count directly to the publication ledger. The recipient authenticates that ledger on its own network before crediting. A finalised coin proof requires only the finalised statement and coin opening together with this ledger authentication. It may cache verified Prepare proofs by their exact statement and keep a bounded cache of individually failed proofs. A failed proof for one delivery must never invalidate unrelated deliveries sharing the sigil. The wallet can hold a genuine prepared coin as pending.

For a prepared coin the recipient checks inclusion of the certified $(d,t)$ under an authenticated publication ledger, verifies its anchor and the complete prefix for that nullifier, and settles independently if the target is the **first raw occurrence after the prepared anchor**. If an occurrence precedes it, including earlier in the same block, a recipient keeps the coin pending. The owner can privately prove that every preceding MAC is invalid, ratchet on the first valid MAC and deliver a finalised coin proof ($f=\mathsf{true}$). That proof opens the coin’s finalisation and fixes the same publication ledger and time. If another valid MAC wins instead, the later tuple cannot settle this preparation. Recipients never receive a MAC key.

The wallet reports receipt, inclusion and settlement distinctly. It marks a coin received only after Receive credits it. The bridge pays only after the settlement checks at its required L1 depth. A Lightning payout service checks settlement under its chosen authenticated ledger and confirmation policy before paying an invoice, even if it already acknowledged the request or obtained a signed inclusion receipt.

### Security considerations

The security claim assumes a sound recursive proof system, binding commitments, a hiding account commitment, a MAC resistant to forgery with the chosen key entropy, and an authentic, available canonical history. The reference implementation’s recursive PCD is a stub. The implementation is unaudited and intended for test funds, and its demo mint is unbacked. A successful demo or an inclusion proof alone does not establish account validity.

* **[Validator](#validator).** Light clients trust its network-bound signed roots, consensus validation and freedom from equivocation. Under validator sequencing they also rely on availability of its ordered blocks. A full node verifies public signatures, anchors, semantic replay suppression, committed occurrence lists and applicable deposit rules. It does not test accounts’ MACs against their secret keys. Conflicting signed roots at one height are evidence of equivocation under the signature assumption. There is no penalty for equivocation or withholding.
* **[Admitting party](#inclusion-receipts).** The publisher under L1 sequencing, or the validator under validator sequencing, promises timely inclusion of the receipted semantic tuple. A complaint needs the signed receipt, its authenticated anchor and deadline root on the same history, and complete evidence that the exact $(d,t)$ is absent throughout $(a,a+A]$. A different occurrence under the same nullifier is compatible with fulfilment. Inclusion behind an earlier valid MAC fulfils the promise even though the later sigil loses. This version defines no penalty.
* **[Bridge](#bridge).** Users entrust deposited BTC to the multisig and rely on it to settle acknowledged, valid claims once its conditions are met. The acknowledgement, settled coin and L1 payout record can be checked independently. The multisig limits what one signer can do. There is no penalty for failure to pay.

A Schnorr signature over $(d,t)$ prevents a classical third party from submitting a fresh tuple under an honest account’s key. Exact semantic replay suppression makes another encoding of the same tuple count once. Anyone can still submit sigils for their own keys subject to admission. An adversary that can break Schnorr can submit distinct admissible entries under an exposed publication key. On an authentic ledger, if only the account owner has the current MAC key, such entries cannot win merely by preceding the owner’s valid MAC. Invalid entries still consume block space, bandwidth, data availability and private proving work. A requirement to fetch and check every earlier occurrence can delay settlement indefinitely if capacity or data availability fails. Bounded pages or recursive steps must cover the whole interval before acceptance. A per-nullifier quota that excludes the owner when earlier junk fills it would defeat this property.

Root attestations, validator blocks, L1 publisher bundles, inclusion receipts and bridge acknowledgements depend on XMSS forgery resistance, authentic service-key configuration and one-time use of each signing leaf. Anyone who obtains a service’s secret key can sign its permitted duties. The SHA3-XMSS research targets 128 bits of classical and 64 bits of quantum security under its stated assumptions. Applying those targets to Glass’s custom height-32 parameters and to multiple service keys requires separate analysis. Ordinary sigil admission still uses Schnorr. A party able to forge it can submit candidates to an honest publisher, which may admit and sign a bundle containing them. The bridge’s Bitcoin custody keys and courier HPKE also use classical elliptic-curve cryptography. [SHA3-XMSS parameter analysis](https://eprint.iacr.org/2025/055)

Quantum compromise of a Schnorr key exposes that key’s signing authority, without itself revealing the independent MAC key, the MAC keys at other indices or the wallet seed. The existing demo wallet starts from a 12-word mnemonic with 128 bits of entropy. A 32-byte derived key does not raise the entropy of the recovery secret. The demo therefore makes no claim to a 128-bit post-quantum search margin.

The public ledger reveals each account sigil’s Schnorr public key, its nullifier, commitment, anchor, MAC, carrier metadata and position. Entries sharing a nullifier link publicly. Under pseudorandom MACs for the fixed private MAC key and hiding commitments, MACs add no known public test linking an honest account’s sigils across Ratchets. A leaked $K_i$ permits testing and generating MACs at that index. Together with the ability to forge its Schnorr signature, this lets an adversary publish a valid MAC on an unusable state commitment before the owner, preventing the account from ratcheting. Identifying which accepted tuple won additionally requires its starting point and authenticated order. The key alone opens neither a balance nor a valid account transition. Other MAC keys derive independently from the seed and genesis context. The seed remains a wallet-wide secret. Neither a coin proof nor a proof-service request discloses $K_i$.

A recipient learns the pending root $R$, count $N$, prepared sigil and anchor or recorded finalisation, the coin’s publication time, and its own leaf and path. Recipients can recognise coins from one batch by comparing $R$, $N$ and the time. Ratchet empties the pending tree, so the tree paths do not link successive batches. A recipient with a prepared coin also observes the public occurrences it must inspect. If there are earlier entries, it depends on the sender to return with a finalised coin proof. The owner’s private checks need not expose individual invalidity witnesses to the recipient. Deposits and withdrawals remain public on L1.

The bridge learns the coin and its prepare proof’s statement; the payout reveals $s$ and $v$. The commitment $w$ is never opened on the ledger, so it provides no public link between the coin and payout.

Under the classical confidentiality assumption for its HPKE suite, a [courier](#courier) sees only ciphertext and metadata. It sees every mailbox’s address and opening, the size and time of every post, read and delete, and every client’s network origin. A wallet collects all its addresses from its courier and keeps its backup there under one key, so the courier can link the wallet’s addresses, including the cards it keeps for each contact, and the wallets that post to them. An operator that also runs the publisher or a vRPC can tie a payment’s sigil to both its parties. Hiding this needs network-level anonymity, which this version does not provide. A payee can associate a previously anonymous coin proof with an identified sender if another attributed payment links them. The elliptic-curve HPKE suite gives no post-quantum confidentiality assurance for recorded messages. Pending trees give no such association across finalisations.

## Future work

* Fork choice, recovery after a Bitcoin reorganisation, and account migration between ledger histories fall outside the [demo’s ledger assumptions](#blocks).
* Removing the trusted validator by replacing root-signature trust with chain-state proofs.
* Cryptanalysis and circuit implementation of the sigil MAC, key commitment and first-valid relation, including post-quantum bounds for the concrete hash and key entropy. Post-quantum bridge custody and courier transport remain open.
* In-place replacement of the L1 bundle signing key or the validator-sequencing key. The network identity commits to that service ID for the life of the network. Before deployment, review the height-32 XMSS parameters and measure full-tree key generation, signing throughput and receipt load. Test durable one-time index allocation and recovery.
* Pin the placement and framing of the MAC, revised sigil, optional receipt and occurrence evidence within the existing coin-proof variants. Publish interoperability vectors for all three delivery cases and their attribution digests using the existing bincode codec.
* A measured bound for authenticated pages and recursive proving work under concentrated same-nullifier traffic, including catch-up, recovery and archival availability.
* BTC-collateralised flatcoins and a BitVM Argo bridge.
* Formal verification, including Lean.
* Atomic swaps, payment channels, and timelocks.
* Penalising broken inclusion receipts, for example through Bitcoin staking.
* Penalising validator equivocation and withholding of signed L2 blocks.
* Further reducing the wire size of sigil anchors.
* **L1 deposit overflow.** Before enabling L1 deposits, support building a full 4,096-coin [deposit tree](#deposit-account) and verifying its inclusion proofs. Define a deterministic rule for every qualifying [deposit output](#deposit-coin) beyond that capacity, including how its value is credited or how the BTC can be recovered. The demo credits only the configured [genesis deposit](#genesis-deposit).
* Deposits and forced inclusion under validator sequencing. Both need each L2 block to name the L1 height it was built against: an *L1 origin*, never decreasing and below the block’s L1 confirmation height. Advancing it is an obligation. The block that advances it past an L1 block must take in that block’s deposits and any sigils posted directly to it, in L1 order. Consensus also bounds how far the origin may trail L1. This also needs a rule that stops the validator from letting a forced sigil’s anchor go stale by producing L2 blocks faster than it advances the origin.

* Multisig via FROST.
* Forward secrecy for recipients of courier messages, which needs interactive key ratchets.
* Padding courier messages so that their sizes do not reveal their kinds.
* Network-level anonymity towards couriers, so that a courier cannot link the addresses one client collects or posts to.
* Limiting spam to mailboxes, which accept posts from anyone. A sender holding one genuine receipt can still make a wallet verify a proof for each distinct junk coin proof.
* Proving ownership of an address in zero knowledge instead of revealing its mailbox opening.
* Wallets on several devices, whose contact updates could fork.
