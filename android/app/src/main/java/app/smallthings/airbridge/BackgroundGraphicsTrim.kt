package app.smallthings.airbridge

import smallthingz.ui.graphics.NoiseTexture

internal object BackgroundGraphicsTrim {
    private var screens = 0

    fun attachScreen() {
        ++screens
    }

    fun detachScreen() {
        // Every VOW window is owned by a counted screen. Its dialogs, root and backdrop
        // are gone before detach, including when another Activity is still visible.
        if (--screens == 0) NoiseTexture.releaseUiResources()
    }
}
