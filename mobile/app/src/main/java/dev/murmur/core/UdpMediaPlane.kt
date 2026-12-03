package dev.murmur.core

import android.util.Log
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * Phone-side UDP media plane — the lossy fast path for live video.
 *
 * Why UDP at all: live video wants the newest frame, never the reliable
 * re-delivery of an obsolete one. TCP cannot express that — a single
 * lost segment head-of-line-blocks every frame behind it, and on a
 * relay path the retransmit delay is a full RTT of frozen video. UDP
 * inverts the semantics: loss is visible per-fragment, an incomplete
 * frame simply never exists, and the seq gap fires FIR — recovery in
 * one frame interval instead of a GOP or a stall.
 *
 * Datagrams are canonical media fragments (murmur_proto::media::dgram,
 * byte-identical layout) sealed whole with the family key — same
 * XChaCha20-Poly1305 nonce||ciphertext shape as envelopes — so they
 * authenticate themselves and need no routing metadata.
 */
object UdpMediaPlane {
    private const val TAG = "murmur-screen"
    private const val HEADER_LEN = 24
    private const val MAX_FRAGMENT = 1400

    /** laptop device id → its advertised UDP port. Filled by
     *  screen_udp_endpoint messages; entries never expire — a stale
     *  port just means datagrams into the void, which the loss
     *  semantics absorb exactly like any other loss. */
    private val endpoints = java.util.concurrent.ConcurrentHashMap<String, Int>()

    @Volatile private var sock: DatagramSocket? = null

    fun setEndpoint(deviceId: String, port: Int) {
        endpoints[deviceId] = port
        Log.i(TAG, "udp endpoint: $deviceId → :$port")
    }

    fun endpointFor(deviceId: String): Int? = endpoints[deviceId]

    private fun socket(): DatagramSocket? {
        sock?.let { return it }
        return runCatching {
            DatagramSocket().also {
                // Keyframes fragment into dozens of datagrams emitted in
                // one tight loop — the default kernel send buffer drops
                // the tail of exactly those bursts. Loss tolerance is by
                // design, but self-inflicted loss is just waste.
                it.sendBufferSize = 4 * 1024 * 1024
                sock = it
            }
        }.onFailure { Log.w(TAG, "udp socket: $it") }.getOrNull()
    }

    /** Fragment, seal and send one encoded frame to the endpoint.
     *  Fire-and-forget by design — a send error is the same outcome
     *  as a lost datagram, and the loss path already knows what to do. */
    fun sendFrame(
        key: FamilyKey, addr: InetAddress, port: Int,
        seq: Long, ts: Long, keyFrame: Boolean, config: Boolean, payload: ByteArray,
    ) {
        val s = socket() ?: return
        val fragCount = maxOf(1, (payload.size + MAX_FRAGMENT - 1) / MAX_FRAGMENT)
        val flags = (if (keyFrame) 1 else 0) or (if (config) 2 else 0)
        for (idx in 0 until fragCount) {
            val start = idx * MAX_FRAGMENT
            val end = minOf((idx + 1) * MAX_FRAGMENT, payload.size)
            val pieceLen = end - start
            val plain = ByteBuffer.allocate(HEADER_LEN + pieceLen).order(ByteOrder.LITTLE_ENDIAN)
            plain.put(byteArrayOf(0x4D, 0x55)) // "MU"
            plain.put(1) // version
            plain.put(flags.toByte())
            plain.putLong(seq)
            plain.putShort(idx.toShort())
            plain.putShort(fragCount.toShort())
            plain.putLong(ts)
            plain.put(payload, start, pieceLen)
            val sealed = key.seal(plain.array())
            runCatching {
                s.send(DatagramPacket(sealed, sealed.size, addr, port))
            }
        }
    }
}
