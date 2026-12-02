package dev.murmur.core

import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * Canonical binary media frame — byte-identical to murmur_proto::media.
 * The one format every hop speaks: sealed inside TCP envelopes, bare in
 * UDP datagrams. Layout (little-endian):
 *   0..2   magic "MF"
 *   2      version (1)
 *   3      flags: bit0 = keyframe, bit1 = encoder config
 *   4..12  seq u64
 *   12..20 ts u64 — phone wallclock ms at encoder dequeue
 *   20..24 payload len u32
 *   24..   H.264 access unit
 */
object MediaFrameCodec {
    val MAGIC = byteArrayOf(0x4D, 0x46) // "MF"
    const val VERSION: Byte = 1
    const val HEADER_LEN = 24

    fun isMedia(buf: ByteArray): Boolean =
        buf.size >= 3 && buf[0] == MAGIC[0] && buf[1] == MAGIC[1] && buf[2] == VERSION

    fun encode(seq: Long, ts: Long, key: Boolean, config: Boolean, payload: ByteArray): ByteArray {
        val buf = ByteBuffer.allocate(HEADER_LEN + payload.size).order(ByteOrder.LITTLE_ENDIAN)
        buf.put(MAGIC)
        buf.put(VERSION)
        buf.put(((if (key) 1 else 0) or (if (config) 2 else 0)).toByte())
        buf.putLong(seq)
        buf.putLong(ts)
        buf.putInt(payload.size)
        buf.put(payload)
        return buf.array()
    }

    data class Decoded(val seq: Long, val ts: Long, val key: Boolean, val config: Boolean, val payload: ByteArray)

    fun decode(buf: ByteArray): Decoded? {
        if (!isMedia(buf) || buf.size < HEADER_LEN) return null
        val bb = ByteBuffer.wrap(buf).order(ByteOrder.LITTLE_ENDIAN)
        bb.position(3)
        val flags = bb.get().toInt()
        val seq = bb.long
        val ts = bb.long
        val len = bb.int
        if (len < 0 || buf.size < HEADER_LEN + len) return null
        return Decoded(
            seq = seq, ts = ts,
            key = flags and 1 != 0, config = flags and 2 != 0,
            payload = buf.copyOfRange(HEADER_LEN, HEADER_LEN + len),
        )
    }
}
