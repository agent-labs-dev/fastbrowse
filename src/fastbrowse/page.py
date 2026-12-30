"""What a page reads and does, as `connect_cdp`'s page returns it, and the errors it raises.

An `Observation` is bounded, for the driver's next action; a `Capture` is complete, for reading; an `Action` is what the
page is asked to do.
"""

from datetime import datetime
from enum import StrEnum

from pydantic import Field, field_serializer

from fastbrowse.models import Attachment, Frozen, Link, Operation, SourceControl, StepFailure, StepOutcome, Unavailable


class Control(Frozen):
    id: str
    """Kept across observations for as long as the same DOM node survives."""
    frame_id: str | None
    frame_origin: str | None = None
    frame_document_key: str | None = Field(default=None, exclude_if=lambda key: key is None)
    form_id: str | None = None
    """The form the page declares this control part of (its form owner, or a form, fieldset or form landmark around
    it), scoped to the frame and document that observed it. What a button click or Enter submits."""
    group_id: str | None = Field(default=None, exclude_if=lambda group: group is None)
    """With no declared form, the container joining this control to the fields nearest it, scoped as `form_id` is.
    Inferred from the page's layout, so it says only which fields sit beside the control, never what it submits."""
    groups: tuple[str, ...] = Field(default=(), exclude_if=lambda groups: not groups)
    """The inferred groups (other controls' `group_id`) whose containers hold this control."""
    retarget_key: str | None = Field(default=None, exclude=True)
    """Browser guard without node ids, tying a replacement to the same semantics and receiving document."""
    role: str
    label: str
    context: str | None = None
    """What tells this control apart from others reading exactly the same: the heading or first line of the
    nearest card, row or section holding it and none of its twins. Table column headers and date field sections
    also name controls whose labels do not collide."""
    operations: frozenset[Operation]
    value: str | None = None
    """Current value; masked for sensitive fields."""
    focused: bool | None = Field(default=None, exclude_if=lambda focused: focused is None)
    """Whether this control owns keyboard focus in its document, when the browser reports it."""
    href: str | None = None
    options: tuple[str, ...] = ()
    chosen: tuple[str, ...] = Field(default=(), exclude_if=lambda chosen: not chosen)
    """The labels chosen in a list that allows several, one each: `value` joins them into one line."""
    input_type: str | None = None
    input_name: str | None = None
    autocomplete: str | None = None
    submit_semantics: str | None = None
    """The form submission triggered by Enter in a field or clicking a submit button."""
    checked: bool | None = None
    selected: bool | None = None
    expanded: bool | None = None
    sensitive: bool = False
    offscreen: bool = False
    screen: int = Field(default=0, exclude_if=lambda screen: screen == 0)
    """Which viewport-height band of the page the control's centre is in, counted from the viewport: 0 inside it, 1
    the screen below, -1 the screen above."""
    read_only: bool = Field(default=False, exclude_if=lambda read_only: not read_only)
    """A field the page marks readonly (`readonly` or `aria-readonly`): it takes a click but not typing."""
    layer: int | None = Field(default=None, exclude_if=lambda layer: layer is None)
    """The layer the control is drawn in, numbered from 1 per observation: an element out of flow, positioned against
    the page and drawn over it, as a popup a page appends to `<body>` is. None for a control in the page itself."""
    disabled: bool | None = Field(default=None, exclude_if=lambda disabled: disabled is None)
    """A control the page has disabled: it offers no operation until the page enables it."""
    no_pointer: bool | None = Field(default=None, exclude_if=lambda no_pointer: no_pointer is None)
    """A control whose style lets no pointer reach it (`pointer-events: none`): no click, hover or drag lands on it."""
    required: bool | None = None
    """A field the page marks required (`required` or `aria-required`)."""
    invalid: bool | None = None
    """A field marked invalid by ARIA or a failed native constraint, without implying submission."""
    validation_message: str | None = Field(default=None, exclude_if=lambda message: message is None)
    """The browser's own words for why a native constraint refuses this field."""
    max_length: int | None = Field(default=None, exclude_if=lambda length: length is None)
    """The most characters this field accepts, when it sets a limit."""
    role_description: str | None = Field(default=None, exclude_if=lambda text: text is None)
    """What the page calls this control's role (`aria-roledescription`), such as "draggable"."""
    description: str | None = Field(default=None, exclude_if=lambda text: text is None)
    """The text the page attaches to this control to describe it (`aria-describedby`), as the page states it."""
    item_position: int | None = Field(default=None, exclude_if=lambda number: number is None)
    """Which item of its list this control is, counted from 1 (`aria-posinset`, or its place among its list's items)."""
    item_count: int | None = Field(default=None, exclude_if=lambda number: number is None)
    """How many items that list holds (`aria-setsize`, or the items counted in the list)."""
    next_page: bool | None = None
    """A link the page marks `rel="next"`: the next page of the list it belongs to."""
    download: bool | None = None
    """A link the page marks with a `download` attribute: activating it saves a file instead of opening a page."""
    drawn: bool | None = Field(default=None, exclude_if=lambda drawn: drawn is None)
    """An image, canvas, video or pointer gesture surface the page takes input on: what it shows is pixels or a
    gesture state, with no page elements inside it to read or act on."""
    pictured: bool | None = Field(default=None, exclude_if=lambda pictured: pictured is None)
    """A control whose card shows a picture while its text leaves it alike to another control or unnamed: the task
    may name it by what the picture shows."""

    @field_serializer("operations", when_used="json")
    def _sorted_operations(self, operations: frozenset[Operation]) -> list[Operation]:
        # A frozenset of strings iterates in hash order, which changes with each process's hash seed, so the
        # same control reached the field writer's prompt as ["click", "fill"] in one run and reversed in the next.
        return sorted(operations)


class Tab(Frozen):
    id: str
    url: str
    title: str
    active: bool
    opener_id: str | None


class DownloadOutcome(StrEnum):
    KEPT = "kept"
    AGAIN = "again"
    """Kept, and the same file as one kept earlier."""
    REFUSED = "refused"


class Download(Frozen):
    """A file the page offered to save."""

    name: str
    """The name the page chose."""
    outcome: DownloadOutcome
    reason: str | None = None
    """Why a refused file was not kept."""
    unread: str | None = None
    """Why the text of a kept file was not read, when reading it was tried and failed."""


class Dialog(Frozen):
    kind: str
    message: str
    default_prompt: str | None = None


class Media(Frozen):
    """One audio or video player's state, read from the element when the page was observed."""

    kind: str
    """`audio` or `video`."""
    label: str | None = None
    """The player's own accessible name, when it has one."""
    heading: str | None = None
    """The nearest heading before the player, which tells unnamed players apart."""
    paused: bool
    ended: bool
    muted: bool
    elapsed_seconds: float
    duration_seconds: float | None = None
    """None while the length is unknown or the stream has no end."""


class Observation(Frozen):
    url: str
    title: str
    page_key: str
    """Fingerprint of the observed page. `act` refuses a key other than the latest observation's, then re-checks
    the target element itself before dispatch; an unrelated change elsewhere on the live page does not block it."""
    captured_at: datetime
    response_status: int | None = Field(default=None, ge=100, le=999)
    """HTTP status of this document, when the browser exposes it; absent for non-HTTP pages."""
    document_key: str = ""
    """Document identity, independent of field edits and scrolling, for access-wall checks."""
    controls: tuple[Control, ...]
    viewport_text: str
    """The visible text in the viewport of every frame the observation read; a cross-origin frame's text follows the
    page's own under a `[Frame: origin]` line."""
    viewport_key: str = ""
    """Identity of the place the viewport shows, from the page's and its scroll containers' scroll positions, so text
    that updates by itself does not make a place look new and a textless place is still told apart."""
    offscreen_text: str = ""
    """The visible text outside the viewport, from every frame the observation read in the same order and form: what
    a read takes in that `viewport_text` leaves out."""
    visual_content: bool = False
    """A visible image, canvas, drawing or video carries state the text and the controls do not, so the verifier
    needs the screenshot even on a text-rich page whose state is the picture itself."""
    modal: str | None = None
    """The accessible name of the open modal dialog the rest of the page sits behind, empty when it has none; None
    when no modal is open. Controls behind an open modal are left out of `controls`."""
    selection: str | None = None
    """The text the page has selected, in its document or its focused text field; None when none is. A selection
    made with Ctrl+A or a drag changes no control or text, yet it is what the next key or toolbar press acts on."""
    selection_place: str | None = None
    """Where `selection` sits, as an opaque address with no page text: the same words selected at another occurrence
    are another target for the next key. None whenever `selection` is."""
    media: tuple[Media, ...] = ()
    """Every audio and video player on the page, shown or not: their state lives in the element, not the page text."""
    tabs: tuple[Tab, ...]
    dialog: Dialog | None = None
    inaccessible_frames: int = Field(default=0, ge=0)
    """Frames whose content could not be read; reported so answers never claim full coverage."""
    inaccessible_frame_origins: tuple[str, ...] = Field(default=(), exclude_if=lambda origins: not origins)
    """The origin of the address the page gave each of those frames, "" for one with none of its own, when a browser
    read the page; a page read over HTTP gives only the count. Told only the count, a reader cannot tell an advert's
    frames from the content it was asked about."""
    can_go_back: bool = False
    """A same-origin http(s) entry sits immediately before the current one in browser history: BACK would leave
    the task's own site otherwise, as a wizard sharing one URL with no earlier entry but `about:blank` does."""
    history_entry: str | None = None
    """The tab's browser history entry this page is: Back, Forward and a reload return to the same one, and a
    navigation, a new tab or `pushState` makes another. None when the browser would not say."""


class BlockKind(StrEnum):
    HEADING = "heading"
    DOCUMENT_TITLE = "document_title"
    PARAGRAPH = "paragraph"
    LIST_ITEM = "list_item"
    TABLE = "table"
    RECORD = "record"
    CODE = "code"
    LINK = "link"
    OBSERVATION = "observation"


class SourceField(Frozen):
    """One structured value's exact place in the rendered capture, in Unicode code points."""

    path: tuple[str, ...]
    start: int = Field(ge=0)
    end: int = Field(ge=0)


class ItemPlace(Frozen):
    """Where an item sits in the list the page draws it in, counted from 1: the page's own `aria-posinset` and
    `aria-setsize` where it declares them, otherwise its place among the rendered items of its list."""

    position: int = Field(ge=0)
    count: int = Field(ge=0)


class PathItem(Frozen):
    """One list item a block sits inside: which item it is within the capture, and its place in its list."""

    item: str
    position: int = Field(ge=0)
    count: int = Field(ge=0)


class Between(Frozen):
    """Where an element read apart from the page text sits among the blocks read in order, by their `source_id`s."""

    before: str | None = None
    """The block read just before the element; None when the element comes first."""
    after: str | None = None
    """The block read just after the element; None when the element comes last."""


class Block(Frozen):
    source_id: str
    source_url: str | None = None
    complete_source: bool = False
    """This block contains the entire downloaded text, with no omitted bytes."""
    kind: BlockKind
    frame_id: str | None
    start: int = Field(ge=0)
    end: int = Field(ge=0)
    """Offsets into `Capture.text`; `text[start:end]` is this block's rendering."""
    heading_path: tuple[str, ...] = ()
    control_context: SourceControl | None = None
    href: str | None = None
    links: tuple[Link, ...] = Field(default=(), exclude_if=lambda links: not links)
    """The links inside this block, with their text's place in `Capture.text`: a link's text alone does not say where
    it leads, nor where a value the page set apart as its own element ends."""
    whole_record: bool = Field(default=False, exclude_if=lambda whole: not whole)
    """This block is all the text the page renders for one item it repeats, such as a comment, card or list row, with
    each part of it that shows no text named in square brackets. A record can be a `list_item` as well as a `record`,
    so its kind does not say this."""
    item_place: ItemPlace | None = Field(default=None, exclude_if=lambda place: place is None)
    """The place of the list item this block is, or sits inside: a label does not say it is the third of the list."""
    item_path: tuple[PathItem, ...] = Field(default=(), exclude_if=lambda path: not path)
    """Every list item this block sits inside, outermost first, its own included, with lists of one: where one item
    ends and a nested one starts. A count of 0 is a size the page says it does not know."""
    in_viewport: bool = Field(default=False, exclude_if=lambda shown: not shown)
    """Some of this block is drawn inside the viewport when the page is captured."""
    fields: tuple[SourceField, ...] = Field(default=(), exclude_if=lambda fields: not fields)
    """Structured values retain their boundaries, so copying one never requires retyping its whitespace."""
    between: Between | None = Field(default=None, exclude_if=lambda between: between is None)
    """For a block read apart from the page text, such as an image's metadata, the blocks the page shows just before
    and after its element."""
    from_control: bool = Field(default=False, exclude_if=lambda written: not written)
    """Code wrote this block from a control's state, such as a field's value or a checked choice: the page shows no
    such text."""


class Capture(Frozen):
    url: str
    title: str
    captured_at: datetime
    sha256: str
    """SHA-256 of `text`; evidence records it so a quote can be re-validated later."""
    text: str
    blocks: tuple[Block, ...]
    inaccessible_frames: int = Field(default=0, ge=0)
    advice: tuple[tuple[int, int], ...] = Field(default=(), exclude_if=lambda advice: not advice)
    """Where code wrote its own advice into `text`, such as a link's title beside its label, as code point ranges with
    the space before each: words code added, not page text."""
    viewport: tuple[int, int] | None = Field(default=None, exclude_if=lambda viewport: viewport is None)
    """The code points of `text` the viewport shows, on a page read without a browser; it can end past the text. A page
    a browser draws says which blocks it shows instead, by `Block.in_viewport`."""


class DragPoint(Frozen):
    """One same-control drag point, normalized to the target's live box."""

    x: float
    y: float


class DragPath(Frozen):
    """The complete pointer path for a drag drawn on one control."""

    press: DragPoint
    points: tuple[DragPoint, ...] = Field(min_length=1)
    release: DragPoint
    shift: bool = False


class Action(Frozen):
    operation: Operation
    url: str | None = None
    target_id: str | None = None
    destination_id: str | None = None
    """Drop target of a drag: the control the dragged element is released onto."""
    drag_path: DragPath | None = None
    """A same-control drag path, normalized to the target's live box."""
    text: str | None = None
    """Value to type or option to select. May hold a resolved secret: never log or persist an Action."""
    secret: bool = False
    """`text` is a resolved secret: the page masks the field so it never renders in a screenshot."""
    tab_id: str | None = None
    secret_origin: str | None = None
    """Origin authorized by the resolver; the receiving document must still match at insertion."""
    files: tuple[Attachment, ...] = ()
    accept_dialog: bool | None = None


class BrowserError(RuntimeError):
    """A browser failure a `Page` raises, with a message safe to put in a run result: never page text."""


class ContextLost(BrowserError):
    """CDP's -32000 server error, which Chrome answers when the document a command addressed was replaced while
    it ran: "Execution context was destroyed", "Cannot find context with specified id", "Inspected target
    navigated or closed". Only the code is kept, as the message can carry page text, and other -32000 failures
    share it, so a reader treats it as a navigation only by reading the page again."""


class BrowserUnavailable(BrowserError, Unavailable):
    """The browser session no longer has a page available for this run."""


class ScreenshotsUnavailable(BrowserError):
    """A page cannot safely attribute pixels to its permitted documents."""


class NavigationTimeout(BrowserError):
    """`Page.navigate` gave up waiting for a document: the CDP command timed out, or the page never became ready.

    Before a run's first step no agent code has acted, so the run ends `error` with `retryable` true. A navigation
    action reports a failed step so the agent can try another destination."""


class SiteUnreachable(BrowserError):
    """`Page.navigate` got nothing from the site: Chrome named a dropped, refused or empty connection.

    Treated as `NavigationTimeout` is: before the first step the site was down, not the agent wrong. A name that
    does not resolve is not one of these; that can be a mistyped address."""


class BrowserUnresponsive(BrowserError, Unavailable):
    """The browser stopped answering: an outage the same run may not meet again, not a failed task."""


class PageUnresponsive(BrowserError):
    """A tab that stopped answering while the browser behind it still answers: a failure driving the page, which ends
    the run as its own error rather than an outage."""


class OriginNotAllowed(BrowserError):
    """A document outside `allowed_origins`. The message never names it: an address can carry a credential."""

    def __init__(self) -> None:
        super().__init__("the page is outside allowed_origins")


class _ScriptError(BrowserError):
    """A script the core evaluated threw in the page, as one can when the page replaced a global it calls."""


class ActResult(Frozen):
    outcome: StepOutcome
    failure: StepFailure | None = None
    page_changed: bool
    detail: str | None = None
    moved: bool = False
    """The action itself took the page elsewhere: its own input event began a navigation or changed the address,
    or it opened a tab. A page that moves on its own time, even to a new document just after the action, is not."""
