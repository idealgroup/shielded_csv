# Glass Coins protocol specification

*Authored by: https://ideal.group/*
*Last revised: 24 Sep 2026*

Glass Coins (formerly known as Shielded CSV) is a private payments protocol designed for maximum throughput and minimal latency. It moves state-transition proofs and their validation to the client, resulting in lightweight consensus. Double-spending is prevented through publication of a **sigil**: an object that nullifies the previous committed account state and commits to a new account state on-chain.

This document outlines the key concepts, data structures, relations, and architecture of a minimum viable version of Glass Coins, instantiated as a metaprotocol on Bitcoin. It treats cryptographic primitives, including zk-SNARKs, as black boxes.

**Table of contents**

[toc]

## Key concepts

### Sigils and finalisation
Account state transitions and validity proofs are kept off-chain and periodically finalised on-chain. An outgoing coin becomes receivable only after the sender proves that the state containing it was finalised.

![Sigils and finalisation](sigils.png)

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

The state $\Sigma_i=\sigma_{i,j_i}$ is the state committed by the published sigil. The double arrow denotes $\mathsf{Initialise}$ for the first publication and  $\mathsf{Ratchet}$ for subsequent publications. It verifies finalisation and produces the first state of the next epoch.

Borrowing from the [Tachyon](https://tachyon.z.cash/) design, consensus prunes historical sigil data. In other words, consensus only guarantees nullifier uniqueness only within a recent window; for older sigils, clients must obtain exclusion proofs from other services, such as a verifiable RPC (vRPC).

### Payment flow

1. The sender constructs outgoing coins using $\mathsf{Send}$.
2. The sender obtains an exclusion proof for its publication key through Glass Coins height $t$, covering the interval from its account anchor through $t$, inclusive.
3. The sender publishes its sigil within $B$ blocks of the exclusion proof end range, i.e. at height $n$, where $1\le n-t\le B,$ and obtains a publication proof.
4. The sender executes $\mathsf{Initialise}$ for its first finalisation, or $\mathsf{Ratchet}$ thereafter, verifying publication and exclusion proofs and, for $\mathsf{Initialise}$, the genesis key derivation.
5. The sender constructs a coin proof establishing that the outgoing coin belongs to the finalised account.
6. The sender sends the coin and its proof to the recipient out-of-band.
7. The recipient verifies the coin proof, checks that it is addressed to him and that he has not received it before, and credits the coin’s value using $\mathsf{Receive}$.

## Architecture

### Consensus layers

| Component             | Responsibility                                                                             |
| --------------------- | ------------------------------------------------------------------------------------------ |
| Glass Coins consensus | Validate sigils, enforce the recent uniqueness window, and maintain the ledger accumulator |
| Multisig bridge       | Handle BTC deposits and withdrawals       |
| L1 Bitcoin            | Hold the native BTC backing asset                                                          |
| DA layer              | Carry published sigil bundles; the initial demo uses Mutinynet                             |

### Unpermissioned nodes
#### Light client
The light client maintains the user’s plaintext account state, proofs, and local accumulator data.

It obtains publication and exclusion proofs from vRPC or archival services, verifies them, and authenticates the ledger roots it receives.

#### Full node
A full node reads the DA layer and independently enforces the Glass Coins consensus rules, including:

* signature verification;
* sigil anchor admissibility;
* deterministic processing of candidate sigils; and
* nullifier uniqueness within the $B$-block window.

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


#### Publisher

The publisher collects sigils into bundles, signs the bundles, and submits them to the DA layer.

In the initial iteration, the publisher and validator are the same party. Publisher signatures may provide preconfirmations, but do not replace the publication and exclusion evidence required by the account relations.

## System parameters
A Glass Coins block corresponds to a DA block containing at least one sigil accepted under the Glass Coins consensus rules. DA blocks containing no accepted sigils do not advance Glass Coins height.

* **$A\ge1$**: The sigil-anchor window, in Glass Coins blocks. A sigil published in block $n$, with anchor at height $a$, is admissible only if its anchor is a ledger prefix and:
  $$
  1\le n-a\le A.
  $$
* **$B\ge1$**: The nullifier uniqueness window, in Glass Coins blocks.
* $\mathsf{MAX\_MONEY}$: The maximum amount in satoshis that an account's balance can contain.
* **Amounts**: Unsigned 64-bit integers, additionally constrained to $[0,\mathsf{MAX\_MONEY}]$.
* **Accumulator lengths and indices**: Unsigned 64-bit integers. Appends must not overflow the length.

Balance arithmetic is integer arithmetic without modular wraparound. Every output balance is range-checked. These bounds do not replace bridge issuance accounting.

## Data structures
#### Account
The plaintext account state is not published on-chain. A hiding, binding commitment to the complete account state is published as part of its sigil. Commitment openings, including blinding randomness, remain private.

An account contains:
* **$\mathsf{id}$**: The long-lived account identifier.
* **$\mathsf{initialised}$**: Whether the account has successfully executed $\mathsf{Initialise}$. An uninitialised account may receive coins and construct pending outgoing coins, but cannot finalise outgoing payments without the genesis key check.
* Key information:
    * **$\mathsf{pubkey}$**: The ephemeral public key used for the account’s next finalisation.
    * **$\mathsf{nullifier}$**: The ephemeral public key that becomes $\mathsf{pubkey}$ after the next successful finalisation. Fresh nullifier keys are generated by the client. Random sampling is a key-generation requirement, not a property established by a circuit.
    * **$\mathsf{nullifierNonce}$**: The scalar nonce $k$ reserved for the genesis signature. It is retained throughout the pre-initialisation states and cleared by $\mathsf{Initialise}$. Later signatures derive their nonces according to BIP340.
* Ledger information:
    * **$\mathsf{anchor}$**: The ledger root at the account’s most recent successful finalisation. Before initialisation, it equals $\mathsf{id.ledgerState}$.
    * **$\mathsf{ledgerState}$**: The latest ledger root incorporated into the account’s proved state.
* Balance and coin information:
    * $\mathsf{balance}$: The account’s integer balance, bounded by $\mathsf{MAX\_MONEY}$.
    * **$\mathsf{receivedCoins}$**: An authenticated map of received coins, keyed by $\mathsf{coinID}$. The account stores its root; the client retains the data needed to construct non-inclusion and update proofs.
    * $\mathsf{sentCoins}$: An append-only accumulator of outgoing coins, in sending order. Its authenticated descriptor binds both its contents and its length $N$. For an MMR, this descriptor includes the leaf count and peaks. The client retains the coins and membership-proof data. A leaf never changes after it is appended.
    * **$\mathsf{finalisedIndex}$**: The number of leading entries of $\mathsf{sentCoins}$ that have been finalised. Entries with zero-based index $i<\mathsf{finalisedIndex}$ are finalised; the remaining entries are pending. Every valid account state satisfies: $0\le \mathsf{finalisedIndex}\le N.$ $\mathsf{Initialise}$ and  $\mathsf{Ratchet}$ set $\mathsf{finalisedIndex}$ to $N$. All other transitions preserve it.

#### ID
An account ID is:

$$
\mathsf{id}=(\mathsf{randomSeed},\mathsf{ledgerState}).
$$

The ledger root binds the account to a point in ledger history. The account’s genesis publication key is derived from the complete ID.

#### Address
An address is a hiding, binding commitment to an account ID. Multiple diversified addresses may commit to the same ID using different blinding randomness.

To receive a coin, the recipient proves that its address opens to the receiving account’s ID.

#### Coin
A coin contains:

* **$\mathsf{coinID}$**: An identifier unique among coins consumed by the recipient account. It need not be globally unique and may be negotiated by sender and recipient.
* **$\mathsf{value}$**: An integer amount in satoshis, bounded by $\mathsf{MAX\_MONEY}$. Zero is permitted.
* **$\mathsf{recipient}$**: The recipient’s address.
* **$\mathsf{anchor}$**: A ledger root under which the coin is proved finalised. This field is absent from the immutable outgoing leaf and supplied by the coin proof.

The immutable outgoing leaf consists of:

$$
(\mathsf{coinID},\mathsf{value},\mathsf{recipient}).
$$

The coin proof supplies the sender account’s anchor. This may be later than the publication that first finalised the coin, since finalised outgoing entries remain in the account’s accumulator.

The receiver records the supplied anchor, but replay protection uses only $\mathsf{coinID}$: that is, a later proof of the same coin ID under a different anchor does not make it receivable again.

#### Ledger
The ledger is an append-only sequence of Glass Coins blocks. Each block contains valid sigils and enforces nullifier uniqueness over the window defined below.

#### Sigil bundle
A sigil bundle contains sigils annotated with the address of the publisher that submitted them to the DA layer.

#### Sigil
A sigil $\xi$ commits to an account state $\Sigma$ and contains:

* **$\mathsf{nullifier}$**: The publication key $\Sigma.\mathsf{pubkey}$.
* **$\mathsf{cm}$**: The hiding, binding commitment $\mathsf{cm}(\Sigma)$.
* **$\mathsf{anchor}$**: A recent ledger root satisfying the consensus anchor-age rule.
* **$\mathsf{sig}$**: A Schnorr signature by the $\mathsf{nullifier}$ key over the account commitment and sigil anchor.

For an account that has already initialised, the publication key was stored as $\mathsf{nullifier}$ in the previous finalised state. The first publication instead uses the genesis key from the account ID.

The sigil anchor and the account anchor are distinct:

* The **sigil anchor** limits when consensus may accept a signed publication.
* The **account anchor** is the starting range of the sigil nullifier's exclusion proof.

#### Signature

Sigils use BIP340 verification, with an additional carried challenge scalar $e$:

$$
\mathsf{sig}=(R,s,e).
$$

Here, $R$ denotes the BIP340 nonce-point encoding. The signed message canonically encodes the account commitment and sigil anchor, with a protocol-specific domain separator.

The challenge is exactly the BIP340 tagged challenge hash, with BIP340 ordering, encoding, and reduction modulo the curve order $r$. The notation

$$
e=\mathsf{Challenge}(P,R,\mathsf{msg})
$$

abbreviates that computation.

Consensus verifies the BIP340 signature and checks that the carried $e$ equals the recomputed challenge. The publication proof binds the account to the exact signature and challenge accepted by consensus.

#### Ledger accumulator

Consensus maintains an MMR with one leaf per Glass Coins block.

![Ledger accumulator](ledger.png)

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
* $\mathsf{smtRoot}$ commits to the set of nullifiers in the most recent $B$ Glass Coins blocks.
* $\mathsf{sigilRoot}$ commits to the ordered list of accepted sigils in the current block.

The Glass Coins height is the leaf’s zero-based MMR index.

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

## Relations
#### Ledger notation and consensus rules

Let $h(\ell)$ denote the height of the newest MMR leaf in ledger root $\ell$.

The SMT at height $n$ contains nullifiers from blocks $(n-B,n].$

When validating a sigil in block $n$, consensus rejects its nullifier if it appears in a prior block in that interval or in an earlier accepted sigil in block $n$.

Within a DA block, candidate sigils are processed in a deterministic order. Only accepted sigils enter $\mathsf{sigilRoot}$ and the nullifier set.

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

$\mathsf{Genesis}$ is the only account-validity base case.

$\mathsf{Receive}$ additionally verifies a coin proof bound to the exact incoming coin.

The predecessor proofs and commitment-opening witnesses are implicit in the relation inputs below. A coin-proof wrapper may keep account-proof statements and witnesses private while exposing the coin and its anchor.

#### Subroutines

##### a) $\mathsf{updateLedgerState}$
After $\mathsf{Genesis}$, this is the only subroutine that changes an account’s ledger root. Its callers specify which other fields change or remain equal.

$$
\mathsf{updateLedgerState}(\sigma,\sigma',\ell,\pi_{\mathsf{hist}})
$$

Constraints:
* Verify that $\sigma.\mathsf{ledgerState}$ is a prefix of $\ell$.
* Set $\sigma'.\mathsf{ledgerState}:=\ell$.

##### b) $\mathsf{verifySigil}$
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
  \begin{align}
  h(\Sigma.\mathsf{anchor})\le h_1 &<h(\Sigma.\mathsf{anchor})+B,\\
  h_{j+1}-h_j &\le B,\\
  h_m &= t.
  \end{align}
  Each snapshot is authenticated under a ledger root of which $\ell_{\mathsf{pub}}$ is an extension, shown by a consistency proof; a snapshot authenticated under $\ell_{\mathsf{pub}}$ itself needs no consistency proof.
* The publication block follows the exclusion endpoint by at most $B$ blocks: $1\le n-t\le B.$ In other words, the client’s exclusion interval and consensus’s uniqueness window together cover all possible earlier publications from the account anchor through publication.

##### c) $\mathsf{applySigil}$
Both $\mathsf{Initialise}$ and $\mathsf{Ratchet}$ use this subroutine.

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
* Set $\sigma'.\mathsf{nullifierNonce}:=\bot$.
* Set $\sigma'.\mathsf{finalisedIndex}:=\Sigma.\mathsf{sentCoins}.N$.
* Set $\sigma'.\mathsf{initialised}:=\mathsf{true}$.
* Preserve $\mathsf{id}$, $\mathsf{balance}$, $\mathsf{receivedCoins}$, and the complete $\mathsf{sentCoins}$ descriptor.

The input must be the exact state committed by the published sigil. Changes to a candidate state require a different commitment; they cannot be applied under an existing signature.

##### d) $\mathsf{checkGenesisKey}$

$$
\mathsf{checkGenesisKey}(\Sigma,\xi.\mathsf{sig},x,k)
$$

Checks genesis key derivation without a scalar multiplication or recomputation of the Schnorr challenge in-circuit.

Constraints:

* $x=\mathsf{H_{scalar}}(\Sigma.\mathsf{id})$, using the protocol’s domain-separated hash-to-scalar function.
* $1\le x<r$.
* $k=\Sigma.\mathsf{nullifierNonce}$.
* $1\le k<r$.
* Using the $s,e$ bound by the publication proof:
  $$
  k+ex\equiv s\pmod r.
  $$

> **Soundness note.** Consensus has verified:
$$
[s]G=R+[e]P.
$$
Together with the scalar equation, this gives:
$$
R=[k]G+[e]([x]G-P).
$$
The commitment in the signed message fixes both $k$ and the account ID, and therefore $x$, before the challenge is determined. Under the random-oracle model, making this hold for $P\ne[x]G$ requires solving the resulting challenge-dependent fixed-point problem. This argument requires a full-length challenge and binding commitment encodings.

#### 0. Genesis
$\mathsf{Genesis}$ requires no on-chain publication. The account may receive coins before $\mathsf{Initialise}$.

##### Private inputs:
* Account seed and genesis ledger root $\ell$.
* Candidate genesis publication key $P$.
* Newly generated next nullifier key.
* Genesis nonce $k$.
* Output account state $\sigma$.

##### Constraints:
* Set $\sigma.\mathsf{id}:=(\mathsf{seed},\ell)$.
* Set $\sigma.\mathsf{ledgerState}:=\ell$.
* Set $\sigma.\mathsf{anchor}:=\ell$.
* Set $\sigma.\mathsf{initialised}:=\mathsf{false}$.
* Set $\sigma.\mathsf{balance}:=0$.
* Set $\sigma.\mathsf{pubkey}:=P$.
* Set $\sigma.\mathsf{nullifier}$ to the supplied next key.
* Set $\sigma.\mathsf{nullifierNonce}:=k$, with $1\le k<r$.
* Set $\mathsf{receivedCoins}$ to its canonical empty root.
* Set $\mathsf{sentCoins}$ to its canonical empty descriptor, with $N=0$.
* Set $\sigma.\mathsf{finalisedIndex}:=0$.

$\mathsf{Genesis}$ does not check the relationship between $P$ and the account ID; instead, $\mathsf{Initialise}$ performs that check.

##### Genesis key generation
Before using an account ID or distributing its addresses, the client resamples its seed until:

$$
x=\mathsf{H_{scalar}}(\mathsf{id})\ne0
$$

and $[x]G$ has even Y. It uses the BIP340 x-only encoding of $[x]G$ as $P$.

The client similarly samples a nonzero $k$ until $[k]G$ has even Y. These point computations and rejection-sampling steps occur outside the circuit.

The accepted $k$ is committed in the account state before the signature challenge is computed. Consequently, the genesis signing procedure uses this precommitted nonce rather than BIP340’s ordinary message-dependent nonce derivation. The resulting signature is verified using BIP340.

##### Genesis signing and retries
A genesis nonce must sign at most one distinct message. The message includes the account commitment and sigil anchor. Retransmitting an identical signed sigil is permitted; signing a changed commitment or anchor with the same nonce is not.

This restriction applies even if the earlier signature was never accepted on-chain.

Before replacing a submitted genesis candidate, the client establishes that:

* the old sigil anchor is no longer admissible for the next publication block; and
* the account’s publication key has not appeared from the account anchor through the current authenticated tip.

The client then discards the old candidate and samples a fresh nonce. With the relations specified here, it regenerates the candidate proof from $\mathsf{Genesis}$ using the same account ID and re-proves any pre-initialisation transitions.

An unsuccessful publication does not itself execute an account transition. A successfully published candidate must be applied to its exact committed state.

Historical exclusion, rather than the signing policy, prevents a later publication under the same key from being accepted as another valid finalisation.

#### 1. Initialise

$\mathsf{Initialise}$ applies the account’s first successful publication.

##### Private inputs:

* Input account state $\Sigma$.
* Sigil $\xi$.
* Scalars $x,k$.
* Publication, exclusion, and history proofs.
* Publication ledger root $\ell_{\mathsf{pub}}$.
* Output state $\sigma'$.

##### Constraints:

* $\Sigma.\mathsf{initialised}=\mathsf{false}$.
* Execute $\mathsf{checkGenesisKey}$.
* Execute $\mathsf{applySigil}$.

#### 2. Update ledger state

Private inputs:

* Account state $\sigma$.
* Ledger root $\ell$.
* History proof $\pi_{\mathsf{hist}}$.
* Output state $\sigma'$.

Constraints:

* Execute $\mathsf{updateLedgerState}$.
* Preserve all other account fields.

#### 3. Ratchet
$\mathsf{Ratchet}$ applies a successful publication after initialisation.

Private inputs:

* Input account state $\Sigma$.
* Sigil $\xi$.
* Publication, exclusion, and history proofs.
* Publication ledger root $\ell_{\mathsf{pub}}$.
* Output state $\sigma'$.

Constraints:

* $\Sigma.\mathsf{initialised}=\mathsf{true}$.
* Execute $\mathsf{applySigil}$.

#### 4. Receive incoming coin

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

#### 5. Send outgoing coin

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

Sender-side avoidance of duplicate recipient coin IDs is a wallet responsibility. Such duplicates cannot both be consumed by the recipient.

#### Publication proofs

A publication proof authenticates:
1. the exact sigil as a leaf of a block’s $\mathsf{sigilRoot}$; and
2. that block’s MMR leaf as the newest leaf under $\ell_{\mathsf{pub}}$.

A lookup intended to finalise an account specifies both its publication key and its account anchor. The service returns the first publication at or after that anchor.

Service behaviour is not trusted: the client verifies publication and exclusion proofs. Returning a later publication cannot bypass $\mathsf{verifySigil}$.

#### Exclusion proofs

For a publication key and requested interval, the vRPC selects authenticated SMT snapshots whose windows cover that interval and proves non-membership in each snapshot.

The client checks snapshot heights, coverage, and authentication under a ledger root that the publication ledger root extends.

#### Coin proofs

A coin proof establishes:

* validity of a sender account state $\sigma$, bound to its complete state commitment;
* membership of the immutable outgoing coin at zero-based index $i$ under $\sigma.\mathsf{sentCoins}$;
* consistency of that accumulator’s authenticated length $N$: $N$ is obtained from the private accumulator descriptor or membership witness and checked against the authenticated accumulator commitment, and need not be an additional public input;
* the bound:
  $$
  0\le i<\sigma.\mathsf{finalisedIndex}\le N;
  $$
* equality of the supplied coin anchor and $\sigma.\mathsf{anchor}$.

The account proof, commitment opening, accumulator descriptor, membership path, and index may be private inputs to a coin-proof wrapper. The wrapper binds its statement to the coin’s ID, value, recipient, and supplied anchor.

Since only $\mathsf{Initialise}$ and $\mathsf{Ratchet}$ advance $\mathsf{finalisedIndex}$, every accepted coin belongs to a prefix committed by a successfully finalised account state.

## Future work

* Fork recovery and account migration between ledger histories.
* Removing the trusted validator by replacing root-signature trust with chain-state proofs.
* Post-quantum nullifier schemes and analysis of their security properties.
* BTC-collateralised flatcoins and a BitVM Argo bridge.
* Formal verification, including Lean.
* Atomic swaps, payment channels, and timelocks.
* Pre-confirmations via Bitcoin staking
* Reduce onchain footprint of sigils: 
	- Eliminate Schnorr challenge
	- Add half aggregation
	- Add compact anchors
* Multisig via FROST