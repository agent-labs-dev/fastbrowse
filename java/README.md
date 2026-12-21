# fastbrowse for Java and Kotlin

A browser agent that picks from the controls a page has. Every page is indexed into the controls it has, and
one LLM conversation names the actions to take. Code owns authorization gates, secret resolution and cost limits, and
sends a done whose answer it cannot back with page quotes back to the LLM.

The client is built from this repository and is not on a package registry. Install it from a checkout with
`mvn -f java/pom.xml install`, then depend on it as `dev.agentlabs:fastbrowse` at the checkout's version (in
`java/pom.xml`). It needs a fastbrowse binary of your own, named by `StartOptions.binaryPath` or `FASTBROWSE_BINARY`.
Java 17 or newer.

```xml
<dependency>
  <groupId>dev.agentlabs</groupId>
  <artifactId>fastbrowse</artifactId>
  <version>0.13.0</version>
</dependency>
```

```kotlin
// Gradle, with mavenLocal() among the repositories
implementation("dev.agentlabs:fastbrowse:0.13.0")
```

```java
try (Fastbrowse fastbrowse = Fastbrowse.start()) {
    RunResult result = fastbrowse.run("What is the top story's title?", RunOptions.builder()
            .start("https://news.ycombinator.com/")
            .limits(Limits.builder().maxDollars(0.25).build())
            .build()).join();
    System.out.println(result.status() + " " + result.answer());
}
```

```kotlin
Fastbrowse.start().use { fastbrowse ->
    val result = fastbrowse.run("What is the top story's title?", RunOptions.builder()
        .start("https://news.ycombinator.com/")
        .build()).await() // kotlinx-coroutines-jdk8; cancelling the coroutine stops the run
    println("${result.status()} ${result.answer()}")
}
```

`Fastbrowse.start()` runs the fastbrowse binary as `fastbrowse serve --stdio`: the one `StartOptions.binaryPath` or
`FASTBROWSE_BINARY` names, and a start with neither fails. Model keys come from the environment, as the fastbrowse command reads them:
`TYPESAFE_API_KEY` for Jev and `OPENROUTER_API_KEY` for the LLM. A run uses a Browser Use Cloud browser with
`BROWSER_USE_API_KEY`, or your own Chrome through the fastbrowse extension with `BrowserOptions.builder().local(true)`;
`.launch(true)` starts a separate Chrome instead.

`run` returns a `CompletableFuture<RunResult>`. A run ends in a `Status`; a run that needs a login or gave up is
read from the result, not thrown. Cancelling the future stops the run, and the next run on the client waits until its
browser has closed. One client runs one task at a time: a second `run` while one is active fails with an
`RpcException` whose code is `Protocol.ERROR_BUSY`. Start one client per concurrent run.

After cancelling the run future, await `Fastbrowse.cancellation(future)` for an optional receipt of reported
steps, known cost lines and finished recordings. It completes after the server replies. A server-side
cancellation carries the receipt on `RpcException.receipt()`. The receipt has no status or answer, and an
unpriced charge remains `unknown`.

`RunOptions` carries the rest: `outputSchema` for structured data, read back from `result.data()`; `secrets`, whose
values stay in your process and are asked for as they are typed; `until`, a check on the address a run ends on; and
`onEvent` and `onFrame` to follow a run as it goes. `outputSchema` and `result.data()` are Jackson 3 `JsonNode`s,
from `tools.jackson.databind`. The
[project README](https://github.com/agent-labs-dev/fastbrowse) covers the statuses, citations and costs.

`BrowserOptions` also takes `cloudExtensions`, `cloudTimeoutMinutes` (60 by default, 1 to 240), `cloudRegion` (`US` or
`EU`), `cloudAllowResizing`, `cloudNetworkPolicyId`, `cloudSolveCaptchas`, `cloudPdfRendererEnabled`, `cloudNoProxy`
and `cloudMetadata` for a cloud browser. A run reads pages over
HTTP until the task needs a browser: `RunOptions.builder().fetch(true)` never starts one, and `browserFirst(true)`
starts one from the first step (the protocol's `browser` field; `browser(...)` says which browser). The server refuses
the two together. `allowedOrigins` limits the documents a run may open, read and control to those exact origins; it
scopes documents, not the network, and a scoped run sends no frames and cannot `record`.
