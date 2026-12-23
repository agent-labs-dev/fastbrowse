package fastbrowse

import (
	"encoding/json"
	"testing"
)

func TestDecodingIntoAUsedEventLeavesOneFieldSet(t *testing.T) {
	var event Event
	for _, line := range []string{
		`{"type": "browser", "live_url": null}`,
		`{"type": "images_held", "reason": "secret_typed"}`,
	} {
		if err := json.Unmarshal([]byte(line), &event); err != nil {
			t.Fatal(err)
		}
	}
	if event.ImagesHeld == nil || event.Browser != nil || event.Step != nil || event.BrowserWarning != nil {
		t.Fatalf("got %+v", event)
	}
}
