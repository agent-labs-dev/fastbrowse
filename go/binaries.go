// The release this module was published with, and the SHA-256 of each platform's fastbrowse archive in it. A release
// writes the values onto the commit it tags go/vX.Y.Z; a checkout of the repository has none, and finds its binary
// through Options.BinaryPath or FASTBROWSE_BINARY.

package fastbrowse

var releaseVersion = "0.14.1"

var releaseChecksums = map[string]string{
	"darwin-arm64": "5c2e587362d1db87636e7c609556009d1fb757aba90dfa7be87f78f218bece85",
	"darwin-x64":   "a29f83f5a4d1b8592d9314cb991cb90d42ec13f7f14aa9328a5e2f227f88ecf8",
	"linux-arm64":  "688fd70302fdf384487d416fc1363044e00b982e5396a29e2bed8276b7b2e7e0",
	"linux-x64":    "4c9813db9efdf64dcc61278ada2e73e114164fe47cec673c5b3ca888c75f34b1",
	"win32-x64":    "b00148927cefbfb72db9ab19dfaaf9a78639a8fa6c96cfa6563dee60bf08de3c",
}
