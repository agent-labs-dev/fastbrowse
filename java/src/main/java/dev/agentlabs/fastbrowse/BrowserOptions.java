package dev.agentlabs.fastbrowse;

import dev.agentlabs.fastbrowse.protocol.CloudRegion;
import dev.agentlabs.fastbrowse.protocol.LocalChrome;
import java.util.List;
import java.util.Map;

/**
 * Which browser a run drives: a Browser Use Cloud browser by default, local Chrome with {@code local}, or a browser
 * that is already running through {@code cdpUrl} or {@code cdpPort}.
 *
 * @param local a browser on this machine instead of a Browser Use Cloud browser: your own Chrome through the fastbrowse
 *     extension, unless {@code launch} asks for a separate one
 * @param chrome which local Chrome, and how; a headed window or a kept profile implies {@code launch}
 * @param cloudProfile the Browser Use Cloud profile a cloud browser starts with
 * @param cdpUrl the DevTools WebSocket URL of a running browser; the run neither starts nor stops it
 * @param cdpPort the DevTools port of a browser running on this machine
 * @param attach drive a window already open in that browser, and open no tab
 * @param targetMatch part of the URL or title of the window to attach to
 * @param foreground bring the run's tab and its window to the front, to watch it
 * @param proxyCountry the two-letter country a cloud browser browses from
 * @param viewportWidth the page's width in CSS pixels, with {@code viewportHeight}
 * @param viewportHeight the page's height in CSS pixels, with {@code viewportWidth}
 * @param cloudExtensions up to three IDs of ready extensions on the Browser Use Cloud account, loaded into a cloud
 *     browser
 * @param cloudTimeoutMinutes how long a cloud browser may live: 60 when null, and the service allows 1 to 240
 * @param extension drive the user's own Chrome through the fastbrowse extension, in a tab group of the run's own
 * @param extensionBrowser the label of the connected browser to use when more than one has the extension
 * @param launch start a separate local Chrome instead of driving your own through the extension; implies
 *     {@code local}
 * @param cloudRegion the Browser Use Cloud region ({@code us} or {@code eu})
 * @param cloudAllowResizing let the cloud live viewer resize the remote viewport; false by default
 * @param cloudNetworkPolicyId optional Browser Use Cloud network policy UUID
 * @param cloudSolveCaptchas whether Browser Use Cloud solves CAPTCHAs automatically; true when null
 * @param cloudPdfRendererEnabled whether Browser Use Cloud's built-in PDF renderer is enabled; true when null
 * @param cloudNoProxy disable the cloud proxy for a direct connection; cannot be combined with {@code proxyCountry}
 * @param cloudMetadata optional key-value metadata labels attached to the cloud browser (at most 10 entries)
 */
public record BrowserOptions(
        boolean local,
        LocalChrome chrome,
        String cloudProfile,
        String cdpUrl,
        Integer cdpPort,
        boolean attach,
        String targetMatch,
        boolean foreground,
        String proxyCountry,
        Integer viewportWidth,
        Integer viewportHeight,
        List<String> cloudExtensions,
        Integer cloudTimeoutMinutes,
        boolean extension,
        String extensionBrowser,
        boolean launch,
        CloudRegion cloudRegion,
        boolean cloudAllowResizing,
        String cloudNetworkPolicyId,
        Boolean cloudSolveCaptchas,
        Boolean cloudPdfRendererEnabled,
        boolean cloudNoProxy,
        Map<String, String> cloudMetadata) {

    /** The constructor published before separate local launch selection was added. */
    public BrowserOptions(boolean local, LocalChrome chrome, String cloudProfile, String cdpUrl,
            Integer cdpPort, boolean attach, String targetMatch, boolean foreground, String proxyCountry,
            Integer viewportWidth, Integer viewportHeight, List<String> cloudExtensions,
            Integer cloudTimeoutMinutes, boolean extension, String extensionBrowser) {
        this(local, chrome, cloudProfile, cdpUrl, cdpPort, attach, targetMatch, foreground, proxyCountry,
                viewportWidth, viewportHeight, cloudExtensions, cloudTimeoutMinutes, extension, extensionBrowser,
                false, null, false, null, null, null, false, null);
    }

    /** The constructor published before Browser Use Cloud v4 options were added. */
    public BrowserOptions(boolean local, LocalChrome chrome, String cloudProfile, String cdpUrl,
            Integer cdpPort, boolean attach, String targetMatch, boolean foreground, String proxyCountry,
            Integer viewportWidth, Integer viewportHeight, List<String> cloudExtensions,
            Integer cloudTimeoutMinutes, boolean extension, String extensionBrowser, boolean launch) {
        this(local, chrome, cloudProfile, cdpUrl, cdpPort, attach, targetMatch, foreground, proxyCountry,
                viewportWidth, viewportHeight, cloudExtensions, cloudTimeoutMinutes, extension, extensionBrowser,
                launch, null, false, null, null, null, false, null);
    }

    /** The default: a Browser Use Cloud browser. */
    public static final BrowserOptions CLOUD = builder().build();

    public static Builder builder() {
        return new Builder();
    }

    public static final class Builder {
        private boolean local;
        private LocalChrome chrome;
        private String cloudProfile;
        private String cdpUrl;
        private Integer cdpPort;
        private boolean attach;
        private String targetMatch;
        private boolean foreground;
        private String proxyCountry;
        private Integer viewportWidth;
        private Integer viewportHeight;
        private List<String> cloudExtensions;
        private Integer cloudTimeoutMinutes;
        private boolean extension;
        private String extensionBrowser;
        private boolean launch;
        private CloudRegion cloudRegion;
        private boolean cloudAllowResizing;
        private String cloudNetworkPolicyId;
        private Boolean cloudSolveCaptchas;
        private Boolean cloudPdfRendererEnabled;
        private boolean cloudNoProxy;
        private Map<String, String> cloudMetadata;

        private Builder() {}

        public Builder local(boolean local) {
            this.local = local;
            return this;
        }

        public Builder launch(boolean launch) {
            this.launch = launch;
            return this;
        }

        public Builder chrome(LocalChrome chrome) {
            this.chrome = chrome;
            return this;
        }

        public Builder cloudProfile(String cloudProfile) {
            this.cloudProfile = cloudProfile;
            return this;
        }

        public Builder cdpUrl(String cdpUrl) {
            this.cdpUrl = cdpUrl;
            return this;
        }

        public Builder cdpPort(int cdpPort) {
            this.cdpPort = cdpPort;
            return this;
        }

        public Builder attach(boolean attach) {
            this.attach = attach;
            return this;
        }

        public Builder targetMatch(String targetMatch) {
            this.targetMatch = targetMatch;
            return this;
        }

        public Builder foreground(boolean foreground) {
            this.foreground = foreground;
            return this;
        }

        public Builder proxyCountry(String proxyCountry) {
            this.proxyCountry = proxyCountry;
            return this;
        }

        public Builder viewport(int width, int height) {
            this.viewportWidth = width;
            this.viewportHeight = height;
            return this;
        }

        public Builder cloudExtensions(List<String> cloudExtensions) {
            this.cloudExtensions = List.copyOf(cloudExtensions);
            return this;
        }

        public Builder cloudTimeoutMinutes(int cloudTimeoutMinutes) {
            this.cloudTimeoutMinutes = cloudTimeoutMinutes;
            return this;
        }

        public Builder extension(boolean extension) {
            this.extension = extension;
            return this;
        }

        public Builder extensionBrowser(String extensionBrowser) {
            this.extensionBrowser = extensionBrowser;
            return this;
        }

        public Builder cloudRegion(CloudRegion cloudRegion) {
            this.cloudRegion = cloudRegion;
            return this;
        }

        public Builder cloudAllowResizing(boolean cloudAllowResizing) {
            this.cloudAllowResizing = cloudAllowResizing;
            return this;
        }

        public Builder cloudNetworkPolicyId(String cloudNetworkPolicyId) {
            this.cloudNetworkPolicyId = cloudNetworkPolicyId;
            return this;
        }

        public Builder cloudSolveCaptchas(Boolean cloudSolveCaptchas) {
            this.cloudSolveCaptchas = cloudSolveCaptchas;
            return this;
        }

        public Builder cloudPdfRendererEnabled(Boolean cloudPdfRendererEnabled) {
            this.cloudPdfRendererEnabled = cloudPdfRendererEnabled;
            return this;
        }

        public Builder cloudNoProxy(boolean cloudNoProxy) {
            this.cloudNoProxy = cloudNoProxy;
            return this;
        }

        public Builder cloudMetadata(Map<String, String> cloudMetadata) {
            this.cloudMetadata = cloudMetadata == null ? null : Map.copyOf(cloudMetadata);
            return this;
        }

        public BrowserOptions build() {
            return new BrowserOptions(local, chrome, cloudProfile, cdpUrl, cdpPort, attach, targetMatch, foreground,
                    proxyCountry, viewportWidth, viewportHeight, cloudExtensions, cloudTimeoutMinutes, extension,
                    extensionBrowser, launch, cloudRegion, cloudAllowResizing, cloudNetworkPolicyId,
                    cloudSolveCaptchas, cloudPdfRendererEnabled, cloudNoProxy, cloudMetadata);
        }
    }
}
