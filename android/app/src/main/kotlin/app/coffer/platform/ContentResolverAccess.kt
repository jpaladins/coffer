// SPDX-License-Identifier: GPL-3.0-or-later
package app.coffer.platform

import app.coffer.data.CofferException
import android.system.OsConstants
import android.system.ErrnoException
import android.os.Environment
import android.os.StatFs
import android.os.ParcelFileDescriptor
import android.content.ContentResolver
import android.content.Intent
import android.net.Uri
import androidx.core.net.toUri
import android.provider.DocumentsContract
import android.system.Os
import android.provider.OpenableColumns
import app.coffer.data.FdOpener
import app.coffer.transfer.ImportSource
import java.io.InputStream
import java.io.ByteArrayOutputStream
import java.io.FileNotFoundException

/** SAF document operations the UI layer needs (seam for tests). */
/**
 * Whether an open file, given the path its descriptor points to, is on the
 * phone's shared storage or an SD/USB drive. Cloud apps hand out a private
 * cached copy or a virtual file: bytes written there after the open may
 * never be uploaded, and nothing would tell the user.
 */
internal fun isLocalPath(path: String): Boolean =
    LOCAL_ROOTS.any { path.startsWith(it) } && !path.startsWith("/mnt/appfuse/")

private val LOCAL_ROOTS = listOf("/storage/", "/sdcard/", "/data/media/", "/mnt/")

enum class FileStatus { Available, Missing, Unknown }

interface DocumentAccess {
    /** Keeps access to [uri] across restarts. */
    fun persist(uri: String)
    fun displayName(uri: String): String?
    /** Free bytes on the storage holding [uri], or null when unknown. */
    fun availableBytes(uri: String): Long? = null
    /** Size of the document in bytes, if the provider reports it. */
    fun fileSize(uri: String): Long? = null
    /** Deletes a document Coffer has just created. */
    fun delete(uri: String) {}
    /** Free bytes on the phone's own storage. */
    fun phoneFreeBytes(): Long? = null
    /** Whether the document still exists; Unknown when the provider cannot say. */
    fun status(uri: String): FileStatus = FileStatus.Unknown
}

class ContentResolverAccess(private val resolver: ContentResolver) : FdOpener, DocumentAccess, ImportSource {
    override fun openReadFd(uri: String): Int {
        val pfd = resolver.openFileDescriptor(Uri.parse(uri), "r") ?: throw FileNotFoundException(uri)
        try {
            // A stream (pipe) cannot be read at random positions, as a container needs.
            Os.lseek(pfd.fileDescriptor, 0, OsConstants.SEEK_CUR)
        } catch (_: ErrnoException) {
            pfd.close()
            throw CofferException.RemoteStorage()
        }
        return pfd.detachFd()
    }

    // "rw", never "w": some providers truncate on "w".
    override fun openWriteFd(uri: String): Int {
        val pfd = resolver.openFileDescriptor(Uri.parse(uri), "rw") ?: throw FileNotFoundException(uri)
        if (!isLocal(uri, pfd)) {
            pfd.close()
            throw CofferException.RemoteStorage()
        }
        return pfd.detachFd()
    }

    private fun isLocal(uri: String, pfd: ParcelFileDescriptor): Boolean {
        if (uri.startsWith("file:")) return true // instrumented tests
        val path = runCatching { Os.readlink("/proc/self/fd/${pfd.fd}") }.getOrNull()
        return path != null && isLocalPath(path)
    }

    override fun deleteDocument(uri: String) {
        DocumentsContract.deleteDocument(resolver, Uri.parse(uri))
    }

    override fun delete(uri: String) {
        runCatching { deleteDocument(uri) }
    }

    override fun phoneFreeBytes(): Long? =
        runCatching { StatFs(Environment.getDataDirectory().path).availableBytes }.getOrNull()

    override fun openInput(uri: String): InputStream =
        resolver.openInputStream(Uri.parse(uri)) ?: throw FileNotFoundException(uri)

    override fun readPrefix(uri: String, maxBytes: Int): ByteArray {
        val input = resolver.openInputStream(Uri.parse(uri)) ?: throw FileNotFoundException(uri)
        return input.use {
            val out = ByteArrayOutputStream()
            val buf = ByteArray(64 * 1024)
            while (out.size() < maxBytes) {
                val n = it.read(buf, 0, minOf(buf.size, maxBytes - out.size()))
                if (n < 0) break
                out.write(buf, 0, n)
            }
            buf.fill(0)
            out.toByteArray()
        }
    }

    override fun persist(uri: String) {
        val u = Uri.parse(uri)
        val rw = Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION
        try {
            resolver.takePersistableUriPermission(u, rw)
        } catch (_: SecurityException) {
            // Read-only providers grant no write access: the vault opens read-only.
            resolver.takePersistableUriPermission(u, Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
    }

    override fun availableBytes(uri: String): Long? = runCatching {
        resolver.openFileDescriptor(Uri.parse(uri), "r")?.use { pfd ->
            val st = Os.fstatvfs(pfd.fileDescriptor)
            st.f_bavail * st.f_frsize
        }
    }.getOrNull()

    override fun fileSize(uri: String): Long? = runCatching {
        resolver.query(uri.toUri(), arrayOf(OpenableColumns.SIZE), null, null, null)?.use {
            if (it.moveToFirst() && !it.isNull(0)) it.getLong(0) else null
        }
    }.getOrNull().let { if (it == 0L) realSize(uri) ?: it else it }

    /**
     * Size of the file itself. Providers may go on reporting the 0 bytes of
     * the moment the document was created, long after Coffer has filled it.
     */
    private fun realSize(uri: String): Long? = runCatching {
        resolver.openFileDescriptor(uri.toUri(), "r")?.use { Os.fstat(it.fileDescriptor).st_size }
    }.getOrNull()

    // A deleted document either has no row any more, throws, or (some
    // providers) reports an empty file: no container is ever 0 bytes. The file
    // itself has the last word, since the reported size may be out of date.
    override fun status(uri: String): FileStatus = try {
        resolver.query(uri.toUri(), arrayOf(OpenableColumns.SIZE), null, null, null)?.use { c ->
            when {
                !c.moveToFirst() -> FileStatus.Missing
                !c.isNull(0) && c.getLong(0) == 0L && (realSize(uri) ?: 0L) == 0L -> FileStatus.Missing
                else -> FileStatus.Available
            }
        } ?: FileStatus.Missing
    } catch (_: FileNotFoundException) {
        FileStatus.Missing
    } catch (_: SecurityException) {
        FileStatus.Missing
    } catch (_: IllegalArgumentException) {
        FileStatus.Missing
    } catch (_: Exception) {
        FileStatus.Unknown
    }

    override fun displayName(uri: String): String? =
        resolver.query(Uri.parse(uri), arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use {
            if (it.moveToFirst()) it.getString(0) else null
        }
}
