package app.lss.offline.core

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class UrlRouterTest {

    @Test
    fun `routes list, digital, and builder character paths to canonical html snapshots`() {
        val list = UrlRouter.classify("https://longstoryshort.app/characters/list/")
        assertEquals(
            RouteTarget.FrontendHtml("routes/characters_list.html", "/characters/list/"),
            list
        )

        val digital = UrlRouter.classify("https://longstoryshort.app/characters/digital/6b0f1cdcca7797fc66bbfc51?modal=wizard")
        assertEquals(
            RouteTarget.FrontendHtml("routes/characters_digital.html", "/characters/digital/"),
            digital
        )

        val builder = UrlRouter.classify("https://longstoryshort.app/characters/builder/6b0f1cdcca7797fc66bbfc51/")
        assertEquals(
            RouteTarget.FrontendHtml("routes/characters_builder.html", "/characters/builder/"),
            builder
        )
    }

    @Test
    fun `login oauth callback and docs pass through cleanly`() {
        val codeCallback = UrlRouter.classify("https://longstoryshort.app/code/?type=signin&state=https://longstoryshort.app/characters/list/")
        assertEquals(RouteTarget.Passthrough, codeCallback)

        val yandexOauth = UrlRouter.classify("https://oauth.yandex.ru/authorize?client_id=123")
        assertEquals(RouteTarget.Passthrough, yandexOauth)
    }

    @Test
    fun `telemetry and service worker are muted`() {
        assertEquals(RouteTarget.MuteTelemetryOrSw, UrlRouter.classify("https://mc.yandex.ru/metrika/tag.js"))
        assertEquals(RouteTarget.MuteTelemetryOrSw, UrlRouter.classify("https://argus.longstoryshort.app/api/1/envelope/"))
        assertEquals(RouteTarget.MuteTelemetryOrSw, UrlRouter.classify("https://longstoryshort.app/sw.js"))
        val font = UrlRouter.classify("https://longstoryshort.app/fonts/sofia-sans-condensed/sofia-sans-condensed-900.woff2")
        assertTrue(font is RouteTarget.FrontendAsset)
        assertEquals("font/woff2", UrlRouter.guessMimeType("/fonts/sofia-sans-condensed/sofia-sans-condensed-900.woff2"))
    }

    @Test
    fun `page data dynamic route maps fallback to literal id placeholder`() {
        val target = UrlRouter.classify("https://longstoryshort.app/page-data/characters/digital/abc123/page-data.json")
        assertTrue(target is RouteTarget.FrontendAsset)
        val asset = target as RouteTarget.FrontendAsset
        assertEquals("assets/page-data/characters/digital/abc123/page-data.json", asset.relativePath)
        assertEquals("assets/page-data/characters/digital/[id]/page-data.json", asset.fallbackPath)

        val literalBracketPd = UrlRouter.classify("https://longstoryshort.app/page-data/characters/digital/[id]/page-data.json")
        assertTrue(literalBracketPd is RouteTarget.FrontendAsset)
        assertEquals(
            "assets/page-data/characters/digital/[id]/page-data.json",
            (literalBracketPd as RouteTarget.FrontendAsset).relativePath
        )

        val encodedBracketBuilder = UrlRouter.classify("https://longstoryshort.app/page-data/characters/builder/%5Bid%5D/page-data.json")
        assertTrue(encodedBracketBuilder is RouteTarget.FrontendAsset)
        assertEquals(
            "assets/page-data/characters/builder/[id]/page-data.json",
            (encodedBracketBuilder as RouteTarget.FrontendAsset).relativePath
        )
    }

    @Test
    fun `legacy s3 avatar url normalizes to hotbox cache key`() {
        val legacy = UrlRouter.classify("https://lss-s3-files.s3.eu-central-1.amazonaws.com/avatar/abc.webp?mod=123")
        val hotbox = UrlRouter.classify("https://hotbox.longstoryshort.app/avatar/abc.webp?mod=123")
        assertTrue(legacy is RouteTarget.Avatar)
        assertTrue(hotbox is RouteTarget.Avatar)
        assertEquals((hotbox as RouteTarget.Avatar).cacheKey, (legacy as RouteTarget.Avatar).cacheKey)
    }
}
