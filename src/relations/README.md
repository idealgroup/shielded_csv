## Relations
### State transitions
Each of these state transitions corresponds to a relation in the non-uniform proof-carrying data (PCD).

0. **Genesis**
The genesis account does not require any on-chain publication of data; in other words, it is created locally and can receive incoming coins prior to its on-chain finalisation.

	- Public inputs/outputs:
		- account state commitment
	- Private inputs:
		- random $\mathsf{seed}$
		- $\mathsf{ledgerAccumulator}$
	- Constraints:
		- initialise blank account (in particular, initial balance must be zero)
        - set account $\mathsf{id} := \mathsf{(seed, ledgerAccumulator)}$
		- update $\mathsf{latestLedgerAccumulator}$ to $\mathsf{ledgerAccumulator}$
		- compute ephemeral privkey $\mathsf{privkey} = \mathsf{H(id)}$
		- pick random ephemeral privkey for finalised state $\mathsf{nextPrivkey}$
		- outputs a commitment to a valid genesis account state

1. **Initialise account**
This state transition occurs after the sigil is published. It is similar to the `Finalise` state transition, but additionally checks for the correct derivation of the private key from the account ID.

    - Private inputs:
        - $\mathsf{seed}$
        - account
        - $\mathsf{sigil} = (\mathsf{pubkey}, \textsf{cm}(\sigma), \textsf{sig})$
        - $\mathsf{sig} = (R, s)$ Schnorr signature using public key $\mathsf{pubkey}$ and nonce $R$ over message $\textsf{cm}(\sigma)$
        - $x, y,$ where $[x]G = P$, $[y]G = R$
    - Constraints:
        - constrain $x = \mathsf{privkey} = \mathsf{H(id)}$
        - constrain $y + e x = s \pmod r$ where $s$ from signature, $e = h(P, R, \textsf{cm}(\sigma))$ and $r$ is curve order
		* recursively verify sigil non-inclusion proof in old blocks
		* recursively verify sigil inclusion proof in current block

2. **Update accumulator**
Update the account's local copy of the global accumulator. This is used for receiving coins. This update can happen at any arbitrary time, including when receiving a coin proof, and after finalisation of an account state.
    - Private inputs:
        - newer accumulator
        - account
    - Constraints:
        * Account accumulator must be in the history of newer accumulator
        * Set account accumulator to newer accumulator

3. **Finalize**
	- Private inputs:
		- vRPC non-inclusion proof of nullifier
		- inclusion proof of account state commitment
		- blinding value used in account state commitment
		- account
	- Constraints:
		* Recursively verify non-inclusion proof
		* Recursively verify inclusion proof
		* State commitment is consistent with current account and blinding value
		* Update $\mathsf{finalisedLedgerAccumulator}$
    	* Move coins from $\mathsf{outgoingCoinAccumulator}$ to $\mathsf{finalisedOutgoingCoins}$, and set the coin times

4. **Update incoming coin accumulator**
	- Private inputs:
		- account
		- incoming coin
		- incoming coin proof
	- Constraints:
		* Verify incoming coin proof
		* Verify recipient
			* Address belongs to current account
		* Update balance
		* Add coin to incoming coin tree

5. **Update outgoing coin accumulator**
	- Private inputs:
		- account
		- recipient
	- Constraints:
		* Check balance is large enough to produce coin
		* Update balance
		* Add new outgoing coin to $\mathsf{outgoingCoinsAccumulator}$
			* We can only set the time of the outgoing coin *after* we finalize

### Non-inclusion proofs
Consensus maintains an SMT over the most recent `B` blocks. For a given range of blocks, the vRPC selects a set of SMT roots that covers this range, and proves non-inclusion of user’s nullifier in these SMTs.

### Inclusion proofs
Consensus maintains an MMR over the most recent `B` blocks. The vRPC serves an inclusion proof of the user's account state commitment in this MMR.

### Coin proofs
Proof of inclusion of a coin in an account's `finalisedOutgoingCoins` accumulator. This is sent to a receiver along with a proof of validity of the originating account.
