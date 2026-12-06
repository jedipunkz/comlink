package io.github.jedipunkz.comlink

import android.Manifest
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.ExperimentalMaterial3ExpressiveApi
import androidx.compose.material3.MaterialExpressiveTheme
import androidx.compose.material3.MotionScheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.dynamicLightColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.platform.LocalContext
import androidx.navigation.NavType
import androidx.navigation.compose.NavHost
import androidx.navigation.compose.composable
import androidx.navigation.compose.rememberNavController
import androidx.navigation.navArgument
import io.github.jedipunkz.comlink.ui.HostEditScreen
import io.github.jedipunkz.comlink.ui.HostKeyDialog
import io.github.jedipunkz.comlink.ui.HostListScreen
import io.github.jedipunkz.comlink.ui.KeyAddScreen
import io.github.jedipunkz.comlink.ui.KeyScreen
import io.github.jedipunkz.comlink.ui.SessionsScreen
import io.github.jedipunkz.comlink.ui.TerminalSettingsScreen
import io.github.jedipunkz.comlink.ui.TerminalScreen

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        // Android 17 blocks connections to local network hosts without
        // this permission. Failed connections are retried, so the answer
        // needs no handling here.
        if (savedInstanceState == null && Build.VERSION.SDK_INT >= 37 &&
            checkSelfPermission(Manifest.permission.ACCESS_LOCAL_NETWORK) != PackageManager.PERMISSION_GRANTED
        ) {
            registerForActivityResult(ActivityResultContracts.RequestPermission()) {}
                .launch(Manifest.permission.ACCESS_LOCAL_NETWORK)
        }
        val app = application as ComlinkApp
        setContent {
            ComlinkTheme {
                App(app)
                HostKeyDialog(app.connections)
            }
        }
    }

    override fun onStart() {
        super.onStart()
        (application as ComlinkApp).connections.onForeground()
    }

    override fun onStop() {
        super.onStop()
        (application as ComlinkApp).connections.onBackground()
    }
}

/** Material 3 Expressive, with colors from the wallpaper (Android 12+). */
@OptIn(ExperimentalMaterial3ExpressiveApi::class)
@Composable
private fun ComlinkTheme(content: @Composable () -> Unit) {
    val dark = isSystemInDarkTheme()
    val context = LocalContext.current
    val colors = when {
        Build.VERSION.SDK_INT >= Build.VERSION_CODES.S ->
            if (dark) dynamicDarkColorScheme(context) else dynamicLightColorScheme(context)
        dark -> darkColorScheme()
        else -> lightColorScheme()
    }
    MaterialExpressiveTheme(colorScheme = colors, motionScheme = MotionScheme.expressive(), content = content)
}

/** Navigation result: ID of a key imported on [Routes.KEY_ADD]. */
private const val ADDED_KEY_ID = "addedKeyId"

/** Navigation routes: patterns for the [NavHost], and builders of concrete routes. */
private object Routes {
    const val HOSTS = "hosts"
    const val SETTINGS = "settings"
    const val EDIT = "edit?hostId={hostId}"
    const val KEY = "key"
    const val KEY_ADD = "key/add"
    const val SESSIONS = "sessions/{hostId}"
    const val TERMINAL = "terminal/{hostId}/{sessionId}"

    fun edit(hostId: String?) = if (hostId == null) "edit" else "edit?hostId=$hostId"
    fun sessions(hostId: String) = "sessions/$hostId"
    fun terminal(hostId: String, sessionId: String) = "terminal/$hostId/$sessionId"
}

@Composable
private fun App(app: ComlinkApp) {
    val nav = rememberNavController()
    val hostArg = navArgument("hostId") { type = NavType.StringType }
    NavHost(navController = nav, startDestination = Routes.HOSTS) {
        composable(Routes.HOSTS) {
            HostListScreen(
                app = app,
                onOpen = { nav.navigate(Routes.sessions(it)) },
                onEdit = { id -> nav.navigate(Routes.edit(id)) },
                onDeviceKey = { nav.navigate(Routes.KEY) },
                onSettings = { nav.navigate(Routes.SETTINGS) },
            )
        }
        composable(Routes.SETTINGS) { TerminalSettingsScreen(app, onBack = { nav.popBackStack() }) }
        composable(
            Routes.EDIT,
            arguments = listOf(navArgument("hostId") { type = NavType.StringType; nullable = true }),
        ) { entry ->
            HostEditScreen(
                app = app,
                hostId = entry.arguments?.getString("hostId"),
                onDone = { nav.popBackStack() },
                onAddKey = { nav.navigate(Routes.KEY_ADD) },
                addedKeyId = entry.savedStateHandle.getStateFlow<String?>(ADDED_KEY_ID, null),
            )
        }
        composable(Routes.KEY) { KeyScreen(app, onBack = { nav.popBackStack() }, onAddKey = { nav.navigate(Routes.KEY_ADD) }) }
        composable(Routes.KEY_ADD) {
            KeyAddScreen(
                app = app,
                onBack = { nav.popBackStack() },
                onImported = { id ->
                    // The host editor, if it opened this screen, selects the key.
                    nav.previousBackStackEntry?.savedStateHandle?.set(ADDED_KEY_ID, id)
                    nav.popBackStack()
                },
            )
        }
        composable(Routes.SESSIONS, arguments = listOf(hostArg)) { entry ->
            val hostId = entry.arguments?.getString("hostId").orEmpty()
            SessionsScreen(
                app = app,
                hostId = hostId,
                onOpen = { nav.navigate(Routes.terminal(hostId, it)) },
                onBack = { nav.popBackStack() },
            )
        }
        composable(
            Routes.TERMINAL,
            arguments = listOf(hostArg, navArgument("sessionId") { type = NavType.StringType }),
        ) { entry ->
            TerminalScreen(
                app = app,
                hostId = entry.arguments?.getString("hostId").orEmpty(),
                sessionId = entry.arguments?.getString("sessionId").orEmpty(),
                onBack = { nav.popBackStack() },
                onSettings = { nav.navigate(Routes.SETTINGS) },
            )
        }
    }
}
