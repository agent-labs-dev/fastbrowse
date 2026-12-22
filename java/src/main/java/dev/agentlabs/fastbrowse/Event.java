package dev.agentlabs.fastbrowse;

import dev.agentlabs.fastbrowse.protocol.BrowserEvent;
import dev.agentlabs.fastbrowse.protocol.BrowserWarningEvent;
import dev.agentlabs.fastbrowse.protocol.ImagesHeldEvent;
import dev.agentlabs.fastbrowse.protocol.StepEvent;

/**
 * One thing a run did or could not do: the browser opening, each step, a browser warning, and images being held back.
 * Exactly one of the four is set.
 */
public record Event(
        BrowserEvent browser, StepEvent step, BrowserWarningEvent browserWarning, ImagesHeldEvent imagesHeld) {
    /** The published two-part constructor, for a browser or a step event. */
    public Event(BrowserEvent browser, StepEvent step) {
        this(browser, step, null, null);
    }
}
