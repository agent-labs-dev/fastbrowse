# fastbrowse for .NET

A browser agent that picks from the controls a page has. Every page is indexed into the controls it has, and
one LLM conversation names the actions to take. Code owns authorization gates, secret resolution and cost limits, and
sends a done whose answer it cannot back with page quotes back to the LLM.

```sh
dotnet add reference path/to/fastbrowse/dotnet/src/Fastbrowse/Fastbrowse.csproj
```

```csharp
using Fastbrowse;
using Fastbrowse.Protocol;

await using var fastbrowse = await FastbrowseClient.StartAsync();
RunResult result = await fastbrowse.RunAsync("What is the top story's title?", new RunOptions
{
    Start = "https://news.ycombinator.com/",
    Limits = new Limits { MaxDollars = 0.25 },
});
Console.WriteLine($"{result.Status} {result.Answer}");
```

`StartAsync` runs a fastbrowse binary of your own as `fastbrowse serve --stdio`: set `StartOptions.BinaryPath` or
`FASTBROWSE_BINARY`, and it throws naming both when neither is set. Model keys come from the environment, as the fastbrowse
command reads them: `TYPESAFE_API_KEY` for Jev and `OPENROUTER_API_KEY` for the LLM. A run uses a Browser Use Cloud
browser with `BROWSER_USE_API_KEY`, or your own Chrome through the fastbrowse extension with
`new BrowserOptions { Local = true }`; `Launch = true` starts a separate Chrome instead. .NET 10 or newer.

A run ends in a `Status`; a run that needs a login or ran out of steps is read from the result, not thrown. Cancelling the
`CancellationToken` stops a run, and `RunAsync` throws `OperationCanceledException` once its browser has closed. One
client runs one task at a time: a second `RunAsync` while one is active throws an `RpcException` whose `Code` is
`ProtocolConstants.ErrorBusy`. Start one client per concurrent run.

Token cancellation throws `RunCancelledException`, an `OperationCanceledException` carrying a `Receipt` of
reported steps, known cost lines and finished recordings. A server-side cancellation carries it on
`RpcException.Receipt`. The receipt has no status or answer, and an unpriced charge remains `unknown`.

`RunOptions` carries the rest: `OutputSchema` for structured data, read back from `result.Data`; `Secrets` and
`ResolveSecret`, whose values stay in your process and are asked for as they are typed; `Until`, a check on the address
a run ends on; and `OnEvent` and `OnFrame` to follow a run as it goes. The
[project README](https://github.com/agent-labs-dev/fastbrowse) covers the statuses, citations and costs.

`BrowserOptions` also takes `CloudExtensions`, `CloudTimeoutMinutes` (60 by default, 1 to 240), `CloudRegion` (`Us` or
`Eu`), `CloudAllowResizing`, `CloudNetworkPolicyId`, `CloudSolveCaptchas`, `CloudPdfRendererEnabled`, `CloudNoProxy`
and `CloudMetadata` for a cloud browser. A run reads pages over
HTTP until the task needs a browser: `RunOptions.Fetch` never starts one, and `RunOptions.BrowserFirst` starts one
from the first step (the protocol's `browser` field; `RunOptions.Browser` says which browser). The server refuses the
two together. `RunOptions.AllowedOrigins` limits the documents a run may open, read and control to those exact
origins; it scopes documents, not the network, and a scoped run sends no frames and cannot `Record`.
