// Console-subsystem companion for terminal and script invocation.
//
// Uses the identical receiver implementation as the GUI binary. The console
// subsystem keeps interactive shells synchronous and preserves pipes, Ctrl+C
// and exit codes without AttachConsole emulation.
include!("main_impl.rs");
