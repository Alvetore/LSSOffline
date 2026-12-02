package app.lss.offline.core

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class GatsbyBundleParserTest {

    @Test
    fun `parses webpack-runtime p_u and miniCssF maps accurately`() {
        val runtime = """
            p.u=function(e){return({170:"1c377de9871869784a9a644e97cd16155818224d",8287:"30cd56ec8b4292fd1d19f6bfd4b67b1689d06305"}[e]?{170:"1c377de9871869784a9a644e97cd16155818224d",8287:"30cd56ec8b4292fd1d19f6bfd4b67b1689d06305"}[e]+"-":"")+{170:"53718071dd5f082d4651",2869:"02ff238d67d57cf6dc32",8287:"646fd8453f9ccffc13c4"}[e]+".js"};
            p.miniCssF=function(e){return({3716:"3716"}[e]?{3716:"3716"}[e]+".":"")+{3716:"ba465d1bbc96f54ac247"}[e]+".css"};
        """.trimIndent()

        val maps = GatsbyBundleParser.parseWebpackRuntime(runtime)
        assertEquals("/1c377de9871869784a9a644e97cd16155818224d-53718071dd5f082d4651.js", maps.resolveJsChunk("170"))
        assertEquals("/02ff238d67d57cf6dc32.js", maps.resolveJsChunk("2869"))
        assertEquals("/3716.ba465d1bbc96f54ac247.css", maps.resolveCssChunk("3716"))
    }

    @Test
    fun `extracts dynamic chunk ids, static fonts, chunk-map, and page-data staticQueryHashes`() {
        val js = """Promise.all([r.e(8287),r.e(2869)]).then(function(){return "/static/pt-mono-regular-f5c1d1.woff2"})"""
        assertEquals(setOf("8287", "2869"), GatsbyBundleParser.extractDynamicChunkIds(js))
        assertEquals(setOf("/static/pt-mono-regular-f5c1d1.woff2"), GatsbyBundleParser.extractStaticAssetPaths(js))

        val css = """@font-face{src:url(/fonts/sofia-sans-condensed/sofia-sans-condensed-900.woff2)}"""
        assertEquals(
            setOf("/fonts/sofia-sans-condensed/sofia-sans-condensed-900.woff2"),
            GatsbyBundleParser.extractStaticAssetPaths(css)
        )

        val chunkMap = """
            {
              "app": ["/app-9576.js"],
              "component---src-pages-characters-builder-[id]-tsx": ["/bld.css", "/bld.js"],
              "component---src-pages-long-unrelated-tsx": ["/unrelated.js"]
            }
        """.trimIndent()
        val paths = GatsbyBundleParser.extractChunkMapPaths(chunkMap)
        assertTrue(paths.contains("/app-9576.js"))
        assertTrue(paths.contains("/bld.css"))
        assertTrue(paths.contains("/bld.js"))
        assertTrue(!paths.contains("/unrelated.js"))

        val pageData = """{"staticQueryHashes":["12345","67890"]}"""
        assertEquals(
            setOf("/page-data/sq/d/12345.json", "/page-data/sq/d/67890.json"),
            GatsbyBundleParser.extractPageDataAssets(pageData)
        )
    }
}
