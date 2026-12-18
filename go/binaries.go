// The release this module was published with, and the SHA-256 of each platform's fastbrowse archive in it. A release
// writes the values onto the commit it tags go/vX.Y.Z; a checkout of the repository has none, and finds its binary
// through Options.BinaryPath or FASTBROWSE_BINARY.

package fastbrowse

var releaseVersion = "0.13.1"

var releaseChecksums = map[string]string{
	"darwin-arm64": "2e26303e068e652a772aa6827cce163cd586ace76de38cefcff76f390238e575",
	"darwin-x64":   "d589caa1ac345a258c81d085d544f6f4d5a221ef0a3926bb0c4b0aa624913341",
	"linux-arm64":  "50e1118a71589a4498d68a7039fae21f95778ca0955b35fb9466f715100773b9",
	"linux-x64":    "dddd9d2e8dc29faa2efc25d1f249b5d260c8d3d5302764f5ea662f15be2ee8f7",
	"win32-x64":    "ee02e58264c5cc1df52865d716304ba5c769d403caa5b1afb78e84a789f4a7bf",
}
