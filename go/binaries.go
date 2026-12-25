// The release this module was published with, and the SHA-256 of each platform's fastbrowse archive in it. A release
// writes the values onto the commit it tags go/vX.Y.Z; a checkout of the repository has none, and finds its binary
// through Options.BinaryPath or FASTBROWSE_BINARY.

package fastbrowse

var releaseVersion = "0.14.0"

var releaseChecksums = map[string]string{
	"darwin-arm64": "43b7fb9e930ab30df6ec95c4470d17a5f1a31402b7ecc5b83f1a7e89ae3046c4",
	"darwin-x64":   "27aa1d74debdd5ebf24da846de9dc1f588a59baea617f371ead14875eb611629",
	"linux-arm64":  "a1e1633fa6911f3fcc430e128f76f9e521900f724eeedea0389d72952b753f5e",
	"linux-x64":    "4216f2f9b9f5d094dd5ca76e1ba7d1e9b57140453553ff59fe2dafe8f9d9114b",
	"win32-x64":    "d7bc1c804df7feede56bc7836820eef7ff0bb4a1c17fa6e159dce6979f19c041",
}
