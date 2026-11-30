// The release this module was published with, and the SHA-256 of each platform's fastbrowse archive in it. A release
// writes the values onto the commit it tags go/vX.Y.Z; a checkout of the repository has none, and finds its binary
// through Options.BinaryPath or FASTBROWSE_BINARY.

package fastbrowse

var releaseVersion = "0.12.2"

var releaseChecksums = map[string]string{
	"darwin-arm64": "04560742232ee4458111fda45de6f437d863862eff167757c29f4f3120c547be",
	"darwin-x64":   "13ef12d7d4d3859267e69be110117fb40a68811b99f69691b316d51b91e2d28d",
	"linux-arm64":  "fb80a26aab689c585566d45f967cdf6501b9023a51f693a8e67789fa3d9e39f7",
	"linux-x64":    "49ca611d7ed544fd9edc037fd3f4c6abdac31982f453a6261f4f413cfdc9204b",
	"win32-x64":    "e192e12eaae4c4fbfdd73fcdbaabc9b1f5f30bdfebd1acac29d3d0cba7365d0d",
}
