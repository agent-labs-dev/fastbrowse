package fastbrowse

import (
	"encoding/json"
	"fmt"
)

// Event is one thing a run did or could not do: the browser opening, each step, a browser warning, and images being
// held back. Exactly one of its fields is set.
type Event struct {
	Browser        *BrowserEvent
	Step           *StepEvent
	BrowserWarning *BrowserWarningEvent
	ImagesHeld     *ImagesHeldEvent
}

func (e *Event) UnmarshalJSON(data []byte) error {
	var tagged struct {
		Type string `json:"type"`
	}
	if err := json.Unmarshal(data, &tagged); err != nil {
		return err
	}
	// A caller may decode into an Event it has used, whose earlier field would stay set beside the new one.
	*e = Event{}
	switch tagged.Type {
	case "browser":
		e.Browser = new(BrowserEvent)
		return json.Unmarshal(data, e.Browser)
	case "step":
		e.Step = new(StepEvent)
		return json.Unmarshal(data, e.Step)
	case "browser_warning":
		e.BrowserWarning = new(BrowserWarningEvent)
		return json.Unmarshal(data, e.BrowserWarning)
	case "images_held":
		e.ImagesHeld = new(ImagesHeldEvent)
		return json.Unmarshal(data, e.ImagesHeld)
	}
	return fmt.Errorf("fastbrowse: an event of unknown type %q", tagged.Type)
}

// DecodeData reads the run's structured data, which RunOptions.OutputSchema shaped, into v.
func (r *RunResult) DecodeData(v any) error {
	return json.Unmarshal(r.Data, v)
}
