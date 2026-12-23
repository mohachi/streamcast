package app.streamcast

/**
 * Minimal H.264 SPS parser: extracts SPS/PPS NALs (with start
 * codes, as MediaCodec csd-0/csd-1 expect) and picture dimensions
 * from an Annex-B access unit. Supports the profile/level forms
 * our senders emit (x264 / VAAPI / MediaCodec, no scaling lists);
 * returns null on anything exotic so callers can fall back.
 */
object SpsParser {

    data class Info(val sps: ByteArray, val pps: ByteArray?, val width: Int, val height: Int)

    private class BitReader(private val data: ByteArray) {
        private var pos = 0 // bit position

        fun u(n: Int): Int {
            var v = 0
            repeat(n) {
                val byteIdx = pos / 8
                if (byteIdx >= data.size) throw IllegalArgumentException("eof")
                val bit = (data[byteIdx].toInt() shr (7 - (pos % 8))) and 1
                v = (v shl 1) or bit
                pos++
            }
            return v
        }

        fun ue(): Int {
            var leadingZeros = 0
            while (true) {
                val bit = u(1)
                if (bit == 1) break
                leadingZeros++
                if (leadingZeros > 31) throw IllegalArgumentException("ue overflow")
            }
            if (leadingZeros == 0) return 0
            return (1 shl leadingZeros) - 1 + u(leadingZeros)
        }

        fun se(): Int {
            val k = ue()
            return if (k % 2 == 0) -(k / 2) else (k + 1) / 2
        }
    }

    private fun rbsp(nal: ByteArray, headerLen: Int): ByteArray {
        // Strip emulation prevention (00 00 03 -> 00 00) after header.
        val out = ArrayList<Byte>(nal.size - headerLen)
        var i = headerLen
        var zeros = 0
        while (i < nal.size) {
            val b = nal[i]
            if (zeros >= 2 && b == 0x03.toByte()) {
                zeros = 0
                i++
                continue
            }
            out.add(b)
            zeros = if (b == 0.toByte()) zeros + 1 else 0
            i++
        }
        return out.toByteArray()
    }

    /** Find NAL units (with start codes) split from an Annex-B AU. */
    fun splitNals(au: ByteArray): List<ByteArray> {
        val starts = ArrayList<Int>()
        var i = 0
        while (i + 3 < au.size) {
            if (au[i] == 0.toByte() && au[i + 1] == 0.toByte() && au[i + 2] == 0.toByte()) {
                if (i + 3 < au.size && au[i + 3] == 1.toByte()) {
                    starts.add(i)
                    i += 4
                    continue
                }
                if (au[i + 2] == 1.toByte()) {
                    starts.add(i)
                    i += 3
                    continue
                }
            }
            i++
        }
        val out = ArrayList<ByteArray>()
        for (idx in starts.indices) {
            val s = starts[idx]
            val e = if (idx + 1 < starts.size) starts[idx + 1] else au.size
            out.add(au.copyOfRange(s, e))
        }
        return out
    }

    private fun nalType(nalWithStart: ByteArray): Int {
        // Skip start code (3 or 4 bytes).
        var off = 0
        while (off < nalWithStart.size && nalWithStart[off] == 0.toByte()) off++
        if (off < nalWithStart.size) off++ // 0x01
        if (off >= nalWithStart.size) return -1
        return nalWithStart[off].toInt() and 0x1F
    }

    private fun nalHeaderLen(nalWithStart: ByteArray): Int {
        var off = 0
        while (off < nalWithStart.size && nalWithStart[off] == 0.toByte()) off++
        return off + 2 // skip 0x01 start-code byte and the NAL header byte
    }

    fun parse(au: ByteArray): Info? {
        return try {
            val nals = splitNals(au)
            val sps = nals.firstOrNull { nalType(it) == 7 } ?: return null
            val pps = nals.firstOrNull { nalType(it) == 8 }
            val r = BitReader(rbsp(sps, nalHeaderLen(sps)))
            val profile = r.u(8)
            r.u(8) // constraint flags
            r.u(8) // level
            r.ue() // sps id
            var chromaFormat = 1
            var separateColourPlane = false
            if (profile == 100 || profile == 110 || profile == 122 || profile == 244 ||
                profile == 44 || profile == 83 || profile == 86 || profile == 118 ||
                profile == 128 || profile == 138 || profile == 139 || profile == 134 || profile == 135
            ) {
                chromaFormat = r.ue()
                if (chromaFormat == 3) separateColourPlane = r.u(1) == 1
                r.ue() // bit_depth_luma_minus8
                r.ue() // bit_depth_chroma_minus8
                r.u(1) // qpprime_y_zero_transform_bypass
                val scalingPresent = r.u(1) == 1
                if (scalingPresent) return null // scaling lists: bail (MVP)
            }
            r.ue() // log2_max_frame_num_minus4
            val pocType = r.ue()
            when (pocType) {
                0 -> r.ue()
                1 -> {
                    r.u(1); r.se(); r.se()
                    val cycles = r.ue()
                    repeat(cycles) { r.se() }
                }
            }
            r.ue() // max_num_ref_frames
            r.u(1) // gaps flag
            val widthMbs = r.ue() + 1
            val heightMapUnits = r.ue() + 1
            val frameMbsOnly = r.u(1) == 1
            if (!frameMbsOnly) r.u(1) // mb_adaptive_frame_field
            r.u(1) // direct_8x8
            var width = widthMbs * 16
            var height = heightMapUnits * 16 * (if (frameMbsOnly) 1 else 2)
            val cropping = r.u(1) == 1
            if (cropping) {
                val cropLeft = r.ue()
                val cropRight = r.ue()
                val cropTop = r.ue()
                val cropBottom = r.ue()
                // Crop units per H.265/SPS spec for 4:2:0 (our senders);
                // monochrome/separate-plane uses 1 x (2 - frame_mbs_only).
                val cropUnitX: Int
                val cropUnitY: Int
                if (chromaFormat == 0 || separateColourPlane) {
                    cropUnitX = 1
                    cropUnitY = if (frameMbsOnly) 1 else 2
                } else {
                    cropUnitX = 2
                    cropUnitY = if (frameMbsOnly) 2 else 4
                }
                width -= (cropLeft + cropRight) * cropUnitX
                height -= (cropTop + cropBottom) * cropUnitY
            }
            if (width <= 0 || height <= 0) null else Info(sps, pps, width, height)
        } catch (e: Exception) {
            null
        }
    }
}
