package app.smallthings.airbridge

import org.junit.Assert.*
import org.junit.Test

class LocalMediaItemScopeTest {
    @Test fun sameSourceKeepsOneSerialAndCoverWhenSeekIsWithdrawnAndRestored() {
        val scope = LocalMediaItemScope()
        val item = LocalMediaItem.from("private-provider-id", -1)
        scope.update(item)
        val serial = requireNotNull(scope.serial)
        scope.update(LocalMediaItem.from("private-provider-id", -1))
        assertEquals(serial, scope.serial)
        assertTrue(scope.coversPublication(serial, 10, null))
        assertTrue(scope.coversPublication(serial, null, 20))
        scope.update(LocalMediaItem.from("second-private-id", -1))
        assertNotEquals(serial, scope.serial)
        assertFalse(scope.coversPublication(serial, null, null))
    }

    @Test fun sameSourceTimeoutThenIdenticalBytesKeepsPublicationUntilExplicitRemoval() {
        val image = byteArrayOf(3, 5, 8)
        val bytes = LocalArtworkBytes()
        bytes.receive(image)
        bytes.markPublished(requireNotNull(bytes.encoded))
        bytes.recheck()
        bytes.receive(null)
        assertNull(bytes.encoded)
        assertSame(image, bytes.published)
        bytes.receive(image.copyOf())
        assertSame(bytes.published, bytes.encoded)
        bytes.receive(byteArrayOf(1))
        assertNotSame(bytes.published, bytes.encoded)
        assertTrue(bytes.withdraw())
        assertNull(bytes.published)
        assertNull(bytes.encoded)
        assertFalse(bytes.withdraw())
    }

    @Test fun queueEvidenceIsLocalToThePlayerAndMissingProofUsesStrictTokenChecks() {
        val scope = LocalMediaItemScope()
        assertNull(LocalMediaItem.from(" ", -1))
        scope.update(LocalMediaItem.from(null, 0))
        val first = requireNotNull(scope.serial)
        scope.update(LocalMediaItem.from(null, 1))
        assertNotEquals(first, scope.serial)
        scope.update(null)
        assertNull(scope.serial)
        assertFalse(scope.coversPublication(first, null, null))
        assertFalse(scope.coversPublication(null, 15, null))
        assertTrue(scope.coversPublication(null, 15, 15))
        scope.update(LocalMediaItem.from(null, 0))
        assertNotEquals(first, scope.serial)
    }
}
