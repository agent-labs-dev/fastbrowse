// The release this module was published with, and the SHA-256 of each platform's fastbrowse archive in it. A release
// writes the values onto the commit it tags go/vX.Y.Z; a checkout of the repository has none, and finds its binary
// through Options.BinaryPath or FASTBROWSE_BINARY.

package fastbrowse

var releaseVersion = "0.13.0"

var releaseChecksums = map[string]string{
	"darwin-arm64": "078b601672d8784fcfe4b188e34c053be56ae9f8485d00f9241727c960563a94",
	"darwin-x64":   "f13b8beaa2325fca9c2b6093d81e2291057461da1262b519850da4577a191dee",
	"linux-arm64":  "da5e9f0c8b4b3e43050a715951b1667f0e811e07cebe8339e54abc9171414614",
	"linux-x64":    "a1046174618990ff6db5626e45c76b96024014932ae6bf6834305ec56034263f",
	"win32-x64":    "cf26769a0cdb30e5098009cb314abba24c7c919b80150195fb965b567e9caf87",
}
