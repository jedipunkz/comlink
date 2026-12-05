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

/** Navigation result: ID of a key imported on "key/add". */
private const val ADDED_KEY_ID = "addedKeyId"

@Composable
private fun App(app: ComlinkApp) {
    val nav = rememberNavController()
    val hostArg = navArgument("hostId") { type = NavType.StringType }
    NavHost(navController = nav, startDestination = "hosts") {
        composable("hosts") {
            HostListScreen(
                app = app,
                onOpen = { nav.navigate("sessions/$it") },
                onEdit = { id -> nav.navigate(if (id == null) "edit" else "edit?hostId=$id") },
                onDeviceKey = { nav.navigate("key") },
                onSettings = { nav.navigate("settings") },
            )
        }
        composable("settings") { TerminalSettingsScreen(app, onBack = { nav.popBackStack() }) }
        composable(
            "edit?hostId={hostId}",
            arguments = listOf(navArgument("hostId") { type = NavType.StringType; nullable = true }),
        ) { entry ->
            HostEditScreen(
                app = app,
                hostId = entry.arguments?.getString("hostId"),
                onDone = { nav.popBackStack() },
                onAddKey = { nav.navigate("key/add") },
                addedKeyId = entry.savedStateHandle.getStateFlow<String?>(ADDED_KEY_ID, null),
            )
        }
        composable("key") { KeyScreen(app, onBack = { nav.popBackStack() }, onAddKey = { nav.navigate("key/add") }) }
        composable("key/add") {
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
        composable("sessions/{hostId}", arguments = listOf(hostArg)) { entry ->
            val hostId = entry.arguments?.getString("hostId").orEmpty()
            SessionsScreen(
                app = app,
                hostId = hostId,
                onOpen = { nav.navigate("terminal/$hostId/$it") },
                onBack = { nav.popBackStack() },
            )
        }
        composable(
            "terminal/{hostId}/{sessionId}",
            arguments = listOf(hostArg, navArgument("sessionId") { type = NavType.StringType }),
        ) { entry ->
            TerminalScreen(
                app = app,
                hostId = entry.arguments?.getString("hostId").orEmpty(),
                sessionId = entry.arguments?.getString("sessionId").orEmpty(),
                onBack = { nav.popBackStack() },
                onSettings = { nav.navigate("settings") },
            )
        }
    }
}
