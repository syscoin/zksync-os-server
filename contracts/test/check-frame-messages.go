// Run inside the pinned Sysgeth module. This compares the exact inputs the
// account tests feed to the wallet verifier, without submitting a transaction.
package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"

	"github.com/ethereum/go-ethereum/crypto/shrincs"
)

type Vector struct {
	Chain        int
	Label, Input string
	Valid        bool
}

func main() {
	raw, err := os.ReadFile(os.Args[1])
	if err != nil {
		panic(err)
	}
	var vectors []Vector
	if err = json.Unmarshal(raw, &vectors); err != nil {
		panic(err)
	}
	passed := map[int][2]int{}
	seen := map[string]bool{}
	for _, v := range vectors {
		name := fmt.Sprintf("%d/%s", v.Chain, v.Label)
		if seen[name] || v.Label == "" {
			panic("missing or duplicate case label")
		}
		seen[name] = true
		encoded, err := hex.DecodeString(v.Input)
		if err != nil || len(encoded) != 2*sha256.Size+shrincs.PublicKeySize+5777 {
			panic("unexpected vector")
		}
		const keyStart = 2 * sha256.Size
		const end = keyStart + shrincs.PublicKeySize
		key, digest, signature := encoded[keyStart:end], encoded[sha256.Size:keyStart], encoded[end:]
		sum := sha256.Sum256(key)
		if !bytes.Equal(sum[:], encoded[:sha256.Size]) {
			panic("key mismatch")
		}
		result := shrincs.Verify(key, digest, signature)
		fmt.Printf("chain %d %s: %t\n", v.Chain, v.Label, result)
		if result != v.Valid {
			panic("Sysgeth disagrees on " + name)
		}
		counts := passed[v.Chain]
		if result {
			counts[0]++
		} else {
			counts[1]++
		}
		passed[v.Chain] = counts
	}
	if len(passed) != 3 {
		panic("unexpected chain count")
	}
	for _, chain := range []int{5757, 57, 5700} {
		if passed[chain] != [2]int{2, 5} {
			panic("missing tests")
		}
	}
	fmt.Printf("verified %d matching inputs\n", len(vectors))
}
