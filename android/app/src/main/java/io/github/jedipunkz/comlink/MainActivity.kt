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
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.navigation.NavType
import androidx.navigation.compose.NavHost
import androidx.navigation.compose.composable
import androidx.navigation.compose.rememberNavController
import androidx.navigation.navArgument
import io.github.jedipunkz.comlink.ui.HostEditScreen
import io.github.jedipunkz.comlink.ui.HostKeyDialog
import io.github.jedipunkz.comlink.ui.HostListScreen
import io.github.jedipunkz.comlink.ui.KeyScreen
import io.github.jedipunkz.comlink.ui.SessionsScreen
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
}

@Composable
private fun ComlinkTheme(content: @Composable () -> Unit) {
    MaterialTheme(
        colorScheme = if (isSystemInDarkTheme()) darkColorScheme() else lightColorScheme(),
        content = content,
    )
}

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
            )
        }
        composable(
            "edit?hostId={hostId}",
            arguments = listOf(navArgument("hostId") { type = NavType.StringType; nullable = true }),
        ) { entry ->
            HostEditScreen(app, entry.arguments?.getString("hostId"), onDone = { nav.popBackStack() })
        }
        composable("key") { KeyScreen(app, onBack = { nav.popBackStack() }) }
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
            )
        }
    }
}
