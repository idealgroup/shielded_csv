# Shielded CSV protocol specification

*Authored by: https://ideal.group/*
*Last revised: 6 Nov 2026*

Shielded CSV is a private payments protocol designed for maximum throughput and minimal latency. It moves state-transition proofs and their validation to the client, resulting in lightweight consensus. Double-spending is prevented through publication of a **sigil**: an object that nullifies the previous committed account state and commits to a new account state on-chain. BTC enters the system through L1 deposits: for each block, consensus finalises a public deposit account whose outgoing coins are that block’s deposits, and the owner of each deposit’s address receives its coin like any other.

This document outlines the key concepts, data structures, relations, and architecture of a minimum viable version of Shielded CSV, instantiated as a metaprotocol on Bitcoin. It treats cryptographic primitives, including zk-SNARKs, as black boxes.

## Key concepts

### Sigils and finalisation
Account state transitions and validity proofs are kept off-chain and periodically finalised on-chain. An outgoing coin becomes receivable only after the sender proves that the state containing it was finalised.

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
\draw[edge] (s1m.north) -- (S1.south) node[midway, right=3pt, lbl, align=left] {epoch 1 ends};
\draw[edge] (S1.north) -- (X1.south) node[midway, right=3pt, lbl] {sign and publish};
\draw[edge] (X1.east) -| (3.2, 0) -- (s21.west);
\node[lbl, anchor=east] at (3.05, -0.7) {Ratchet};
\node[lbl, align=left, anchor=west] at (3.3, 1.4) {verifies $\Pi_1$ under $\ell_1$};

\draw[edge] (s21.east) -- (dots.west);
\draw[edge] (dots.east) -- (s2n.west);
\node[lbl, align=center] at (8.3, 1.45) {Send, Receive,\\Update ledger state};

\draw[edge] (s2n.north) -- (S2.south) node[midway, right=3pt, lbl] {epoch 2 ends};
\draw[edge] (S2.north) -- (X2.south) node[midway, right=3pt, lbl] {sign and publish};
\draw[edge] (X2.east) -| (14.6, 0) -- (s31.west);
\node[lbl, anchor=east] at (14.45, -0.7) {Ratchet};
\node[lbl, align=left, anchor=west] at (14.7, 1.4) {verifies $\Pi_2$ under $\ell_2$};

\end{tikzpicture}
$$

An account progresses through epochs. Within each epoch, it may perform multiple off-chain transitions. At the end of an epoch, it publishes a sigil committing to its final state:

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

The state $\Sigma_i=\sigma_{i,j_i}$ is the state committed by the published sigil. The double arrow denotes $\mathsf{Ratchet}$. It verifies finalisation and produces the first state of the next epoch.

Borrowing from the [Tachyon](https://tachyon.z.cash/) design, consensus prunes historical sigil data. In other words, consensus only guarantees nullifier uniqueness only within a recent window; for older sigils, clients must obtain exclusion proofs from other services, such as a verifiable RPC (vRPC).

### Payment flow

1. The sender constructs outgoing coins using $\mathsf{Send}$.
2. The sender obtains an exclusion proof for its publication key through Shielded CSV height $t$, covering the interval from its account anchor through $t$, inclusive.
3. The sender publishes its sigil within $B$ blocks of the exclusion proof end range, i.e. at height $n$, where $1\le n-t\le B,$ and obtains a publication proof.
4. The sender executes $\mathsf{Ratchet}$, verifying publication and exclusion proofs.
5. The sender constructs a coin proof establishing that the outgoing coin belongs to the finalised account.
6. The sender sends the coin and its proof to the recipient out-of-band.
7. The recipient verifies the coin proof, checks that it is addressed to him and that he has not received it before, and credits the coin’s value using $\mathsf{Receive}$.

### Deposit flow

BTC enters Shielded CSV through an L1 transaction paying $\mathsf{BRIDGE\_SCRIPT}$. Since L1 Bitcoin is also the DA layer, consensus sees the deposit in the block that confirms it. For every such block, consensus builds a deposit account whose outgoing coins are the block’s deposits, and inserts a deposit sigil finalising it. The deposit account’s key is a nothing-up-my-sleeve point, so the account is public and nobody else can publish for it.

A deposit has two roles, which may be the same party: the **depositor**, who pays BTC on L1, and the **recipient**, who owns the address the deposit names and credits the coin. The depositor needs no Shielded CSV account, only an L1 wallet that can add an $\mathsf{OP\_RETURN}$ output.

1. The recipient hands the depositor a 32-byte address, through an invoice or otherwise.
2. The depositor broadcasts a transaction with an output paying $\mathsf{BRIDGE\_SCRIPT}$ and an $\mathsf{OP\_RETURN}$ output carrying that address.
3. The transaction confirms in DA block $n$, at Shielded CSV height $h$. From the ledger root $\ell$ at height $h-1$ and the block’s deposit outputs, consensus builds the deposit account state $\Sigma_{\mathsf{dep}}$ and places its deposit sigil first in the leaf for $h$. The validator signs a ledger root $\ell_{\mathsf{pub}}$ covering that leaf.
4. Someone rebuilds $\Sigma_{\mathsf{dep}}$ from $\ell$ and the block’s deposit outputs, obtains the deposit sigil’s publication proof from any full node or vRPC, and constructs the deposit coin proof for the coin.
5. The recipient’s account verifies the coin proof and credits the coin using $\mathsf{Receive}$.

Step 4 uses only public data, so the recipient, the depositor, or a vRPC may perform it; the recipient needs only the coin proof, or only the outpoint, from which it can build the proof itself. Beyond L1 confirmation, the only latency is the validator signing the root, which it does for every block regardless.

A deposit may pay any address, including one of an existing account. The recipient retains nothing beyond its seed: it recovers a deposit from L1 data and the address opening.

$\Sigma_{\mathsf{dep}}$ is a function of public data, so a deposit sigil is publicly auditable: any party with an L1 view recomputes $\mathsf{cm}(\Sigma_{\mathsf{dep}})$ for a block and compares it with the sigil consensus inserted. A validator that credits a deposit L1 does not contain, inflates one, or omits one is caught by every full node, in the same way as one that accepts an invalid sigil. Anyone can also check that the total value of all deposit sigils does not exceed the total ever paid to $\mathsf{BRIDGE\_SCRIPT}$.

### Confirmations

A payment passes through three kinds of confirmation, each a statement about the sigil that finalises it:

1. **Preconfirmation.** The publisher has promised that consensus will accept the sigil (see Preconfirmations).
2. **L2 confirmation.** A publication proof places the sigil under a ledger root the validator has signed, or under a prefix of one.
3. **L1 confirmations.** The sigil has $k$ L1 confirmations when the DA transaction carrying it has $k$ confirmations on Bitcoin.

The first L1 confirmation precedes the L2 confirmation, since the validator signs a root only after the DA block carrying the sigil exists.

For a light client, L2 confirmation is what makes a sigil final: every root the validator signs extends the roots it signed before, so a sigil under a signed root stays in every later one. This rests on the validator safety assumptions (see Validator). Further L1 confirmations measure how deeply Bitcoin has buried the sigil’s data; they become the finality condition once chain-state proofs replace the trusted validator (see Future work).

Confirmation is a property of the sigil, not of the account. An L2-confirmed sigil finalises the account only through $\mathsf{Ratchet}$, which additionally requires an exclusion proof that no earlier publication of the same key exists. A publication proof, and so $\mathsf{Ratchet}$, depends only on L2 confirmation, which already follows the first L1 confirmation; neither the relations nor the wallet count further L1 confirmations.

### Preconfirmations

A sigil is **preconfirmed** when the publisher has admitted it and answered with a publisher receipt: the publisher’s signature over the sigil, promising that consensus will accept it. A preconfirmation gives the sender low-latency assurance that a payment will land, before the DA block carrying it exists.

1. The sender signs its sigil, records it as its account’s single live sigil, and submits it to the publisher.
2. The publisher checks that the sigil would be accepted by consensus in the next Shielded CSV block: a valid signature, an anchor admissible for that block, and a nullifier that is neither in the uniqueness window nor in a different sigil the publisher has already admitted. It durably records the sigil and answers with a receipt.
3. The sender verifies the receipt against the publisher key it pins, and against its exact live sigil, and stores it with that sigil. The payment is now preconfirmed.
4. The publisher bundles the sigil, signs the bundle, and submits it to the DA layer. If the DA layer loses the bundle, for example through a reorganisation, the publisher submits the same bundle again.

The publisher can keep this promise because the L1 block producers only decide when its bundles land, and it controls every condition consensus applies to a bundled sigil: it checks each one at admission, keeps at most one bundle in flight, and refuses a sigil whose anchor would become inadmissible before the bundles ahead of it land. It needs no validator to do so, so the publisher may be a separate party from the validator.

A preconfirmation is a promise, not evidence. It never substitutes for the publication and exclusion proofs that $\mathsf{Ratchet}$ verifies, and the account makes no further transition until the sigil is published and ratcheted on. The recipient of a coin learns nothing from it: a coin becomes receivable only once its sender’s state is finalised.

A preconfirmation is attributable, and its deadline is implicit in the sigil. Consensus can accept a sigil with anchor height $a$ only in blocks $n$ with $1\le n-a\le A$, so once the ledger passes height $a+A$ without it, the promise is broken. The receipt, a signed root at height $a+A$, and an SMT exclusion proof showing the nullifier absent from blocks $(a,a+A]$, or a publication proof placing a different sigil under it there, together form transferable evidence that the publisher broke its promise; each ledger leaf also commits to the publisher that bundled its sigil. Since $A\le B$, the single SMT snapshot at height $a+A$ covers that whole range. This version defines no penalty for such evidence (see Future work).

## Architecture

### Consensus layers

| Component             | Responsibility                                                                             |
| --------------------- | ------------------------------------------------------------------------------------------ |
| Shielded CSV consensus | Validate sigils, enforce the recent uniqueness window, insert deposit sigils, and maintain the ledger accumulator |
| Multisig bridge       | Hold BTC deposited to $\mathsf{BRIDGE\_SCRIPT}$ and handle withdrawals                     |
| L1 Bitcoin            | Hold the native BTC backing asset and carry deposit transactions                           |
| DA layer              | Carry published sigil bundles; L1 Bitcoin is also the DA layer, and the initial demo uses Mutinynet |

### Unpermissioned nodes
#### Light client
The light client maintains the user’s plaintext account state, proofs, and local accumulator data.

It obtains publication and exclusion proofs from vRPC or archival services, verifies them, and authenticates the ledger roots it receives.

#### Full node
A full node reads the DA layer and independently enforces the Shielded CSV consensus rules, including:

* signature verification;
* sigil anchor admissibility;
* deterministic processing of candidate sigils;
* nullifier uniqueness within the $B$-block window; and
* deposit extraction, recomputing each block’s deposit sigil directly from the L1 block.

It maintains the ledger accumulator and recent validation state. Historical proof-serving data may be pruned.

#### Verifiable RPC (vRPC)
A vRPC retains a range of historical sigils and corresponding accumulator data, and serves publication and exclusion proofs.

Its responses are verified by clients. No correctness assumption is placed on the service.

#### Archival node
An archival node retains historical sigils and the data required to serve older publication and exclusion proofs.

### Permissioned parties

#### Validator
The validator enforces the consensus rules and signs ledger MMR roots.

Light clients relying on these signatures trust the validator to enforce the rules, construct the accumulator correctly, and not equivocate. These are safety assumptions in addition to the liveness assumption of non-censorship.

The signed roots also commit to deposit sigils. Full nodes recompute each deposit sigil from L1, so a validator that invents or omits a deposit is detected in the same way as one that accepts an invalid sigil. Light clients take deposit sigils from the signed root, which is the existing safety assumption.


#### Publisher

The publisher collects sigils into bundles, signs the bundles, and submits them to the DA layer.

It admits the sigils senders submit to it only if consensus would accept them in the next block, and answers each admitted sigil with a publisher receipt, which preconfirms it (see Preconfirmations). It retains admitted sigils and its published bundles durably, and resubmits a bundle the DA layer loses. Receipts do not replace the publication and exclusion evidence required by the account relations.

The publisher may be a separate party from the validator. In the initial iteration they are the same party.

### Wallet
The wallet is the client-side implementation of the account relations. It holds the plaintext account state and keys, and follows these rules, which are not enforced by any circuit.

#### Genesis key generation
The client generates $P$ and $\mathsf{salt}$ outside the circuit. It should derive $P$ from its seed and $\ell$, so that no two of its accounts share a genesis key.

#### Deposits
A deposit is credited by whoever owns the address in its $\mathsf{OP\_RETURN}$, so a wallet is involved on the receiving side even when the depositor is a plain L1 wallet. A deposit output with a malformed $\mathsf{OP\_RETURN}$, or naming an address nobody owns, is unrecoverable. When the wallet is itself the depositor, it constructs the deposit transaction rather than handing the user a bridge address to pay.

A deposit is public on L1: the output value and the recipient address are visible to everyone, forever, as in any transparent-to-shielded transfer. The receiving wallet hands out a fresh diversified address for every expected deposit and never reuses it in an ordinary invoice, so that the L1 link reaches only that one address.

The receiving wallet discovers deposits by watching L1 for $\mathsf{BRIDGE\_SCRIPT}$ outputs naming its addresses, and on recovery from seed it scans for them. It can build the deposit coin proof itself, so it needs nothing from the depositor beyond the transaction.

#### Signing and retries
A publication key must have at most one live sigil. Retransmitting an identical signed sigil is permitted; signing a changed commitment or anchor under the same key is not, while the earlier sigil may still be accepted.

Before replacing a submitted candidate, the client establishes that:

* the old sigil anchor is no longer admissible for the next publication block; and
* the account’s publication key has not appeared from the account anchor through the current authenticated tip.

The client then discards the old candidate and signs the current state.

An unsuccessful publication does not itself execute an account transition. A successfully published candidate must be applied to its exact committed state.

Historical exclusion, rather than the signing policy, prevents a later publication under the same key from being accepted as another valid finalisation.

#### Confirmations
The wallet pins the publisher key of the network it uses. On submission, it accepts a publisher receipt only if the receipt verifies under that key and over its exact live sigil, and keeps the receipt with that sigil. It reports a payment as preconfirmed only while it holds such a receipt. A sigil found already in the ledger, after an earlier submission whose answer was lost, has no receipt and is not reported as preconfirmed.

It reports a payment as L2-confirmed once a publication proof for its sigil verifies under an authenticated ledger root. That is earlier than the payment’s finalisation, which also requires the exclusion proof $\mathsf{Ratchet}$ verifies.

## System parameters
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
* $\mathsf{MAX\_MONEY}$: The maximum amount in satoshis that an account's balance can contain.
* **Amounts**: Unsigned 64-bit integers, additionally constrained to $[0,\mathsf{MAX\_MONEY}]$.
* **Accumulator lengths and indices**: Unsigned 64-bit integers. Appends must not overflow the length.

Balance arithmetic is integer arithmetic without modular wraparound. Every output balance is range-checked. These bounds do not replace bridge issuance accounting.

## Data structures
#### Account
The plaintext account state is not published on-chain. A hiding, binding commitment to the complete account state is published as part of its sigil. Commitment openings, including blinding randomness, remain private.

An account contains:
* **$\mathsf{id}$**: The long-lived account identifier.
* Key information:
    * **$\mathsf{pubkey}$**: The ephemeral public key used for the account’s next finalisation.
    * **$\mathsf{nullifier}$**: The ephemeral public key that becomes $\mathsf{pubkey}$ after the next successful finalisation. Fresh nullifier keys are generated by the client. Random sampling is a key-generation requirement, not a property established by a circuit.
* Ledger information:
    * **$\mathsf{anchor}$**: The ledger root at the account’s most recent successful finalisation. Before the first finalisation, it equals the ledger root bound by $\mathsf{id}$.
    * **$\mathsf{ledgerState}$**: The latest ledger root incorporated into the account’s proved state.
* Balance and coin information:
    * $\mathsf{balance}$: The account’s integer balance, bounded by $\mathsf{MAX\_MONEY}$.
    * **$\mathsf{receivedCoins}$**: An authenticated map of received coins, keyed by $\mathsf{coinID}$. The account stores its root; the client retains the data needed to construct non-inclusion and update proofs.
    * $\mathsf{sentCoins}$: An append-only accumulator of outgoing coins, in sending order. Its authenticated descriptor binds both its contents and its length $N$. For an MMR, this descriptor includes the leaf count and peaks. The client retains the coins and membership-proof data. A leaf never changes after it is appended.
    * **$\mathsf{finalisedIndex}$**: The number of leading entries of $\mathsf{sentCoins}$ that have been finalised. Entries with zero-based index $i<\mathsf{finalisedIndex}$ are finalised; the remaining entries are pending. Every valid account state satisfies: $0\le \mathsf{finalisedIndex}\le N.$ $\mathsf{Ratchet}$ sets $\mathsf{finalisedIndex}$ to $N$. All other transitions preserve it.

#### ID
An account ID is:

$$
\mathsf{id}=\mathsf{H}(\ell,P,\mathsf{salt}),
$$

using a domain-separated hash. Here, $\ell$ is the ledger root at which the account is created, $P$ is its genesis publication key, and $\mathsf{salt}$ is a secret.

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

The coin proof supplies the sender account’s anchor. This may be later than the publication that first finalised the coin, since finalised outgoing entries remain in the account’s accumulator.

The receiver records the supplied anchor, but replay protection uses only $\mathsf{coinID}$: that is, a later proof of the same coin ID under a different anchor does not make it receivable again.

#### Deposit coin
A **deposit output** is an output paying $\mathsf{BRIDGE\_SCRIPT}$ in an L1 transaction that carries a well-formed $\mathsf{OP\_RETURN}$: exactly one $\mathsf{OP\_RETURN}$ output whose data is a single 32-byte push, an address committing to the recipient’s account ID. An output paying $\mathsf{BRIDGE\_SCRIPT}$ in a transaction without one is not a deposit output, and its funds cannot be credited.

Each deposit output at outpoint $(\mathsf{txid},\mathsf{vout})$, of $\mathsf{value}$ satoshis, becomes the **deposit coin** with leaf

$$
(\mathsf{coinTag},\mathsf{value},\mathsf{recipient})
=(\mathsf{H}(\mathsf{txid},\mathsf{vout}),\ \mathsf{value},\ \mathsf{address}),
$$

using a domain-separated hash, so that distinct outpoints give distinct tags. Its $\mathsf{coinID}$ is $\mathsf{H}_{\mathsf{dep}}(\mathsf{coinTag})$. The deposit coins of a DA block are ordered by (transaction index, $\mathsf{vout}$).

#### Deposit account
For a DA block with at least one deposit output, confirming at Shielded CSV height $h$, let $\ell$ be the ledger root at height $h-1$. The block’s **deposit account state** $\Sigma_{\mathsf{dep}}$ is a function of $\ell$ and the block’s deposit outputs alone:

* $\mathsf{pubkey}:=\mathsf{nullifier}:=P_{\mathsf{dep}}(\ell)$, a nothing-up-my-sleeve point obtained by a standard hash-to-curve of $\ell$ under a protocol domain separator, so that no party can know its discrete logarithm. Nobody can therefore sign for the deposit account. The key is computed from $\ell$, by consensus and inside the coin proof alike; it is never a free witness. The account is never ratcheted, so its $\mathsf{nullifier}$ is unused.
* $\mathsf{id}:=\mathsf{H}(\ell,P_{\mathsf{dep}}(\ell),\mathsf{salt}_{\mathsf{dep}})$, where $\mathsf{salt}_{\mathsf{dep}}$ is a protocol constant.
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

#### Ledger
The ledger is an append-only sequence of Shielded CSV blocks. Each block contains the accepted sigils of one DA block, led by its deposit sigil if the block has deposit outputs, and enforces nullifier uniqueness over the $B$-block window defined below.

#### Sigil bundle
A sigil bundle contains sigils annotated with the address of the publisher that submitted them to the DA layer.

#### Publisher receipt
A publisher receipt for a sigil $\xi$ is a BIP340 signature by the publisher key $Q$ over

$$
\mathsf{H}_{\mathsf{rcpt}}(Q,\ \xi.\mathsf{nullifier},\ \xi.\mathsf{cm},\ \xi.\mathsf{anchor},\ \xi.\mathsf{sig}),
$$

with a protocol-specific domain separator. The publisher signs bundles with the same key, so the separator must differ from the bundle signature’s: a receipt can never be read as a signed bundle, nor a signed bundle as a receipt. Binding $Q$ prevents a receipt from being attributed to another publisher. The message binds no network identifier, so each network must use a distinct publisher key.

#### Sigil
A sigil $\xi$ commits to an account state $\Sigma$ and contains:

* **$\mathsf{nullifier}$**: The publication key $\Sigma.\mathsf{pubkey}$.
* **$\mathsf{cm}$**: The hiding, binding commitment $\mathsf{cm}(\Sigma)$.
* **$\mathsf{anchor}$**: A recent ledger root satisfying the anchor-age rule ($A$, see System parameters).
* **$\mathsf{sig}$**: A Schnorr signature by the $\mathsf{nullifier}$ key over the account commitment and sigil anchor.

The publication key was stored as $\mathsf{nullifier}$ in the previous finalised state. The first publication instead uses the genesis key bound by the account ID. A deposit sigil uses the deposit key bound by the deposit account’s ID and carries no signature.

The sigil anchor and the account anchor are distinct:

* The **sigil anchor** limits when consensus may accept a signed publication.
* The **account anchor** is the starting range of the sigil nullifier's exclusion proof.

#### Signature

Sigils use BIP340 signatures:

$$
\mathsf{sig}=(R,s).
$$

Here, $R$ denotes the BIP340 nonce-point encoding. The signed message canonically encodes the account commitment and sigil anchor, with a protocol-specific domain separator.

Consensus verifies the BIP340 signature of every published sigil; the deposit sigil it inserts itself has none. The publication proof binds the account to the exact sigil accepted by consensus.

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

#### Invoice format/Payment requests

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

Every request may run to bech32m's 1023 characters, however note that this reduces the checksum guarantees slightly (compared to staying below the 90 character limit).

A payer refuses a request for another network and also accepts a bare 64-hex address as a request with no courier, amount or memo.

Without a courier the payer hands the coin proof over itself.


## Relations
#### Ledger notation and consensus rules

Let $h(\ell)$ denote the height of the newest MMR leaf in ledger root $\ell$.

The SMT at height $n$ contains nullifiers from blocks $(n-B,n].$

When validating a sigil in block $n$, consensus rejects its nullifier if it appears in a prior block in that interval or in an earlier accepted sigil in block $n$.

Within a DA block, candidate sigils are processed in a deterministic order. Only accepted sigils enter $\mathsf{sigilRoot}$ and the nullifier set.

Consensus accepts a sigil from a bundle only with a valid signature. The only unsigned sigil in any block is the deposit sigil, which consensus constructs from the L1 block itself and never takes from a bundle; a bundled sigil whose nullifier is a deposit key is rejected like any other unsigned one.

A ledger-history proof establishes that one root is a prefix of another. Prefix proofs may be reflexive: a root is a prefix of itself.

#### Root authentication

A history proof establishes extension, not consensus validity. Clients authenticate an adopted ledger root using the validator’s signature, and authenticate earlier roots through history proofs linking them to that adopted root.

Account proofs bind their $\mathsf{ledgerState}$ to their proof statement. Clients must not treat an account proof as anchored to an authenticated ledger unless that bound root is authenticated or proved to be a prefix of an authenticated root.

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

#### Subroutines

**a) $\mathsf{updateLedgerState}$**

After $\mathsf{Genesis}$, this is the only subroutine that changes an account’s ledger root. Its callers specify which other fields change or remain equal.

$$
\mathsf{updateLedgerState}(\sigma,\sigma',\ell,\pi_{\mathsf{hist}})
$$

Constraints:
* Verify that $\sigma.\mathsf{ledgerState}$ is a prefix of $\ell$.
* Set $\sigma'.\mathsf{ledgerState}:=\ell$.

**b) $\mathsf{verifySigil}$**

Checks that $\xi$ is the first publication of the account’s publication key at or after its account anchor and commits to the exact state $\Sigma$.

$$
\mathsf{verifySigil}
(\Sigma,\xi,\Pi_{\mathsf{pub}},\Pi_{\mathsf{excl}},\ell_{\mathsf{pub}})
$$

Constraints:
* $\xi.\mathsf{nullifier}=\Sigma.\mathsf{pubkey}$.
* $\xi.\mathsf{cm}=\mathsf{cm}(\Sigma)$, using the private commitment opening.
* $\Pi_{\mathsf{pub}}$ proves inclusion of the exact sigil in the $\mathsf{sigilRoot}$ at height $n$, where $n=h(\ell_{\mathsf{pub}}).$
* $\Pi_{\mathsf{excl}}$ proves that $\Sigma.\mathsf{pubkey}$ is absent from SMT snapshots at heights $h_1<\dots<h_m, m\ge1.$ The snapshots cover the interval from the account anchor through $t$, inclusive:
  $$
  \begin{align*}
  h(\Sigma.\mathsf{anchor})\le h_1 &<h(\Sigma.\mathsf{anchor})+B,\\
  h_{j+1}-h_j &\le B,\\
  h_m &= t.
  \end{align*}
  $$
  Each snapshot is authenticated under a ledger root of which $\ell_{\mathsf{pub}}$ is an extension, shown by a consistency proof; a snapshot authenticated under $\ell_{\mathsf{pub}}$ itself needs no consistency proof.
* The publication block follows the exclusion endpoint by at most $B$ blocks: $1\le n-t\le B.$ In other words, the client’s exclusion interval and consensus’s uniqueness window together cover all possible earlier publications from the account anchor through publication.

**c) $\mathsf{applySigil}$**

$\mathsf{Ratchet}$ uses this subroutine.

$$
\mathsf{applySigil}
(\Sigma,\sigma',\xi,\Pi_{\mathsf{pub}},
\Pi_{\mathsf{excl}},\ell_{\mathsf{pub}},\pi_{\mathsf{hist}})
$$

Constraints:
* Execute $\mathsf{verifySigil}$.
* Execute $\mathsf{updateLedgerState} (\Sigma,\sigma',\ell_{\mathsf{pub}},\pi_{\mathsf{hist}}).$
* Set $\sigma'.\mathsf{anchor}:=\ell_{\mathsf{pub}}$.
* Set $\sigma'.\mathsf{pubkey}:=\Sigma.\mathsf{nullifier}$.
* Set $\sigma'.\mathsf{nullifier}$ to a newly generated ephemeral public key.
* Set $\sigma'.\mathsf{finalisedIndex}:=\Sigma.\mathsf{sentCoins}.N$.
* Preserve $\mathsf{id}$, $\mathsf{balance}$, $\mathsf{receivedCoins}$, and the complete $\mathsf{sentCoins}$ descriptor.

The input must be the exact state committed by the published sigil. Changes to a candidate state require a different commitment; they cannot be applied under an existing signature.

#### 0. Genesis
$\mathsf{Genesis}$ requires no on-chain publication. The account may receive coins before its first finalisation.

Private inputs:

* Genesis ledger root $\ell$.
* Genesis publication key $P$.
* Salt $\mathsf{salt}$.
* Newly generated next nullifier key.
* Output account state $\sigma$.

Constraints:

* Set $\sigma.\mathsf{id}:=\mathsf{H}(\ell,P,\mathsf{salt})$.
* Set $\sigma.\mathsf{ledgerState}:=\ell$.
* Set $\sigma.\mathsf{anchor}:=\ell$.
* Set $\sigma.\mathsf{balance}:=0$.
* Set $\sigma.\mathsf{pubkey}:=P$.
* Set $\sigma.\mathsf{nullifier}$ to the supplied next key.
* Set $\mathsf{receivedCoins}$ to its canonical empty root.
* Set $\mathsf{sentCoins}$ to its canonical empty descriptor, with $N=0$.
* Set $\sigma.\mathsf{finalisedIndex}:=0$.

No other transition changes $\mathsf{id}$ or $\mathsf{pubkey}$, and only $\mathsf{Ratchet}$ changes $\mathsf{anchor}$. Hence the ID fixes both the account’s first publication key and the start of its first exclusion interval.

> **Soundness note.** Two genesis states with the same ID carry the same publication key $P$ and account anchor $\ell$. The first publication of $P$ at or after $\ell$ excludes every later one via $\mathsf{verifySigil}$, so at most one of them is finalised. A coin credited to both is therefore spent at most once.
$P$ may have been published before $\ell$. Every sigil committing to this account binds $\mathsf{id}$ through $\mathsf{cm}(\Sigma)$ and hence $\ell$, so it is published after $\ell$. A publication under another ID commits to a different state and cannot be applied here.

#### 1. Update ledger state

Private inputs:

* Account state $\sigma$.
* Ledger root $\ell$.
* History proof $\pi_{\mathsf{hist}}$.
* Output state $\sigma'$.

Constraints:

* Execute $\mathsf{updateLedgerState}$.
* Preserve all other account fields.

#### 2. Ratchet
$\mathsf{Ratchet}$ applies a successful publication.

Private inputs:

* Input account state $\Sigma$.
* Sigil $\xi$.
* Publication, exclusion, and history proofs.
* Publication ledger root $\ell_{\mathsf{pub}}$.
* Output state $\sigma'$.

Constraints:

* Execute $\mathsf{applySigil}$.

#### 3. Receive incoming coin

Private inputs:

* Account state $\sigma$.
* Incoming coin $c$ and coin proof $\pi_c$.
* Opening of the recipient address to $\sigma.\mathsf{id}$.
* Ledger-history proof $\pi_{\mathsf{hist}}$, when needed.
* Non-inclusion proof $\pi_{\mathsf{abs}}$ for $\mathsf{c.coinID}$.
* Output state $\sigma'$.

Constraints:

* Recursively verify $\pi_c$, bound to the exact coin and supplied anchor.
* Verify that $\mathsf{c.recipient}$ opens to $\sigma.\mathsf{id}$.
* Verify that $\mathsf{c.coinID}$ is absent from $\sigma.\mathsf{receivedCoins}$.
* Merge the ledger views:
  * If the account ledger root is a proper prefix of the coin anchor, invoke $\mathsf{updateLedgerState}$ with the coin anchor as target.
  * If the coin anchor is a proper prefix of the account ledger root, verify that history proof and preserve $\mathsf{ledgerState}$.
  * If the roots are equal, preserve $\mathsf{ledgerState}$.
* Insert $c$ at key $\mathsf{c.coinID}$ by recomputing the authenticated-map root using the same path that established non-inclusion.
* Constrain $0\le c.\mathsf{value}\le\mathsf{MAX\_MONEY}$.
* Set:
  $$
  \sigma'.\mathsf{balance}
  =\sigma.\mathsf{balance}+c.\mathsf{value},
  $$
  without wraparound and with the result at most $\mathsf{MAX\_MONEY}$.
* Preserve all other account fields.

The history check always places the coin anchor in the history of the output account’s ledger root. Only the first case changes that root.

#### 4. Send outgoing coin

Private inputs:

* Account state $\sigma$.
* Outgoing coin $c$, with no anchor.
* Accumulator append witness, if required.
* Output state $\sigma'$.

Constraints:
* Constrain $0\le c.\mathsf{value}\le\mathsf{MAX\_MONEY}$.
* Check $\sigma.\mathsf{balance}\ge c.\mathsf{value}$.
* Check that $\mathsf{c.anchor}$ is unset.
* Set $\sigma'.\mathsf{balance} =\sigma.\mathsf{balance}-c.\mathsf{value}.$
* Prove that the outgoing coin is appended at index $N$ to $\mathsf{sentCoins}$, preserving every existing leaf.
* Set the new authenticated length to $N+1$, without overflow.
* Preserve all other account fields, including $\mathsf{finalisedIndex}$.

Sender-side avoidance of duplicate coin tags towards one recipient is a wallet responsibility. Such duplicates cannot both be consumed by the recipient.

#### Publication proofs

A publication proof authenticates:
1. the exact sigil as a leaf of a block’s $\mathsf{sigilRoot}$; and
2. that block’s MMR leaf as the newest leaf under $\ell_{\mathsf{pub}}$.

A sigil has one as soon as it is L2-confirmed, under a root the validator signed (see Confirmations). That requires the DA block carrying the sigil, but further L1 confirmations add nothing to it.

A lookup intended to finalise an account specifies both its publication key and its account anchor. The service returns the first publication at or after that anchor.

Service behaviour is not trusted: the client verifies publication and exclusion proofs. Returning a later publication cannot bypass $\mathsf{verifySigil}$.

#### Exclusion proofs

For a publication key and requested interval, the vRPC selects authenticated SMT snapshots whose windows cover that interval and proves non-membership in each snapshot.

The client checks snapshot heights, coverage, and authentication under a ledger root that the publication ledger root extends.

#### Coin proofs

A coin proof is a wrapper whose public statement is the coin’s $\mathsf{coinID}$, $\mathsf{value}$, $\mathsf{recipient}$, and supplied $\mathsf{anchor}$. Every other input is private, and the recipient learns neither which case was proved nor any inner witness. $\mathsf{Receive}$ verifies the wrapper under a single verification key. The wrapper proves one of the two cases below; each derives $\mathsf{coinID}$ from the opened leaf’s $\mathsf{coinTag}$ under its own domain separator, so the two cases can never expose the same $\mathsf{coinID}$.

**a) Finalised account coin.**

Private inputs: account-validity proof, opening of $\mathsf{cm}(\sigma)$, the $\mathsf{sentCoins}$ descriptor, membership path, and index $i$.

Constraints:

* Verify the account-validity proof of a sender account state $\sigma$, bound to its complete state commitment.
* Verify membership of the immutable outgoing leaf $(\mathsf{coinTag},\mathsf{value},\mathsf{recipient})$ at zero-based index $i$ under $\sigma.\mathsf{sentCoins}$.
* Set $\mathsf{coinID}:=\mathsf{H}_{\mathsf{send}}(\mathsf{coinTag})$.
* Check the accumulator’s authenticated length $N$: $N$ is obtained from the private accumulator descriptor or membership witness and checked against the authenticated accumulator commitment, and need not be an additional public input.
* Constrain
  $$
  0\le i<\sigma.\mathsf{finalisedIndex}\le N.
  $$
* Check that the supplied anchor equals $\sigma.\mathsf{anchor}$.

Since only $\mathsf{Ratchet}$ advances $\mathsf{finalisedIndex}$, every coin accepted in this case belongs to a prefix committed by a successfully finalised account state.

**b) Deposit coin.**

Private inputs: ledger root $\ell$, the deposit outputs of one DA block in order, index $i$, publication ledger root $\ell_{\mathsf{pub}}$, and publication proof $\Pi_{\mathsf{pub}}$.

Constraints:

* Compute $P_{\mathsf{dep}}(\ell)$ and $\Sigma_{\mathsf{dep}}$ from $\ell$ and the deposit outputs, as given under the deposit account.
* Verify that $\Pi_{\mathsf{pub}}$ places the sigil $(P_{\mathsf{dep}}(\ell),\mathsf{cm}(\Sigma_{\mathsf{dep}}),\ell,\bot)$ in the $\mathsf{sigilRoot}$ at height $h(\ell_{\mathsf{pub}})$.
* Check that $(\mathsf{coinTag},\mathsf{value},\mathsf{recipient})$ is the leaf of the $i$-th deposit coin, with $0\le i<N$.
* Set $\mathsf{coinID}:=\mathsf{H}_{\mathsf{dep}}(\mathsf{coinTag})$.
* Constrain $0\le\mathsf{value}\le\mathsf{MAX\_MONEY}$.
* Check that the supplied anchor equals $\ell_{\mathsf{pub}}$.

No account-validity proof and no exclusion proof are involved. The sigil’s nullifier is a point nobody can sign for, so the only way it enters a $\mathsf{sigilRoot}$ is consensus inserting it from the L1 block; and consensus inserts one deposit sigil per block under a key specific to that block’s $\ell$, so the question $\mathsf{verifySigil}$’s exclusion proof answers, whether an earlier publication of the same key exists, does not arise.

> **Soundness note.** A list of deposit outputs other than the one consensus extracted from L1 yields a different $\mathsf{cm}(\Sigma_{\mathsf{dep}})$, hence a sigil in no $\mathsf{sigilRoot}$, since the commitment is binding and the blinding is fixed. The proof therefore shows that the coin is one of the deposits consensus recorded for that block, and nothing more: whether consensus extracted L1 faithfully is the audit described under the deposit flow. A deposit coin’s ID is unique to its outpoint and lies in a domain no sent coin can reach, so the recipient’s $\mathsf{receivedCoins}$ credits it at most once and nobody can pre-empt it.

## Future work

* Fork recovery and account migration between ledger histories.
* Removing the trusted validator by replacing root-signature trust with chain-state proofs.
* Post-quantum nullifier schemes and analysis of their security properties.
* BTC-collateralised flatcoins and a BitVM Argo bridge.
* Formal verification, including Lean.
* Atomic swaps, payment channels, and timelocks.
* Penalising broken preconfirmations, e.g. via Bitcoin staking
* Reduce onchain footprint of sigils: 
	- Add half aggregation
	- Add compact anchors
* Multisig via FROST
