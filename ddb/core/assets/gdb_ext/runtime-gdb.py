# Annotations are evaluated lazily (PEP 563). This file is executed by *gdb's*
# embedded Python, whose version is decided by how gdb was built, not by whatever
# is on PATH -- a stock gdb on Ubuntu 20.04 embeds Python 3.8. Several signatures
# below use `X | None` (3.10+) and `dict[str, object]` (3.9+); without this import
# they are evaluated at def time and the module dies with
#
#   TypeError: unsupported operand type(s) for |: 'type' and 'NoneType'
#
# gdb reports that only as a traceback on the console and carries on, so the
# failure is quiet: none of the MI commands below get registered, and DDB's calls
# to -exec-interrupt-if-running and -record-time-and-continue come back as
# "Undefined MI command". That silently disables pause-time compensation -- the
# debuggee sees the full pause -- which is exactly the bug this line prevents.
from __future__ import annotations

from typing import Dict, List, Optional, Callable
import os
from enum import Enum
import socket
import time
import struct
import platform
import inspect
import signal
import re
import gdb  # type: ignore

# try:
#     import debugpy
# except ImportError:
#     print("Failed to import debugpy")

# try:
#     import random
#     # port = random.randint(5700, 5800)
#     port = 5800
#     debugpy.listen(("localhost", port))
#     print(f"Waiting for debugger attach: {port}")
#     debugpy.wait_for_client()
# except Exception as e:
#     print(f"Failed to attach debugger: {e}")


class DdbExitPolicy(gdb.Parameter):
    """Keep the inferior exit policy with GDB when its DDB connection is lost."""

    def __init__(self):
        super().__init__("ddb-on-exit", gdb.COMMAND_SUPPORT, gdb.PARAM_ENUM,
                         ["detach", "kill"])
        self.value = "detach"
        self.set_doc = "Set whether DDB kills or detaches inferiors when GDB exits."
        self.show_doc = "Show DDB's inferior exit policy."
        self.closing = False
        if hasattr(gdb.events, "gdb_exiting"):
            gdb.events.gdb_exiting.connect(self.cleanup)
        else:
            # Older GDB releases route EOF through quit, but lack the exit event.
            gdb.execute("define hook-quit\npython ddb_exit_policy.cleanup(None)\nend")

    def get_set_string(self):
        return ""

    def get_show_string(self, value):
        return "DDB inferior exit policy is " + value

    def cleanup(self, _event):
        if self.closing or self.value != "kill":
            return
        self.closing = True
        gdb.execute("set confirm off")
        for inferior in gdb.inferiors():
            if not inferior.pid:
                continue
            try:
                gdb.execute("inferior " + str(inferior.num), to_string=True)
                gdb.execute("kill", to_string=True)
            except gdb.error as error:
                gdb.write("DDB could not kill inferior on exit: " + str(error) + "\n", gdb.STDERR)


ddb_exit_policy = DdbExitPolicy()


class LogLevel(Enum):
    ERROR = "ERROR"
    WARNING = "WARNING"
    INFO = "INFO"
    DEBUG = "DEBUG"
    TRACE = "TRACE"


def log_level_to_int(level: LogLevel) -> int:
    level_map = {
        LogLevel.ERROR: 40,
        LogLevel.WARNING: 30,
        LogLevel.INFO: 20,
        LogLevel.DEBUG: 10,
        LogLevel.TRACE: 5,
    }
    return level_map.get(level, 0)


gdb.write("Loading DDB support.\n")
FAKETIME_INITIAL_VALUE = "-00000000000000000000.000000000"
FAKETIME_NO_CACHE_NAME = "FAKETIME_NO_CACHE"
FAKETIME_NO_CACHE_VALUE = "1"
G_LOG_LEVEL = LogLevel.INFO


def dbg(level: LogLevel, *args):
    curr_frame = inspect.currentframe()
    if log_level_to_int(level) < log_level_to_int(G_LOG_LEVEL):
        return
    out_str = f"[({level.value}) "
    if curr_frame is not None:
        frame = curr_frame.f_back
        if frame is not None:
            filename = frame.f_code.co_filename
            lineno = frame.f_lineno
            funcname = frame.f_code.co_name
            out_str += f"{filename}:{lineno} in {funcname}] "
            for arg in args:
                out_str += f"{arg!r} "
            out_str += "\n"
            gdb.write(out_str)
            return
    else:
        out_str += "unknown location] "
        for arg in args:
            out_str += f"{arg!r} "
        out_str += "\n"
        gdb.write(out_str)


class Arch(Enum):
    X86_64 = "x86_64"
    AARCH64 = "aarch64"


class Reg(Enum):
    PC = "pc"
    SP = "sp"
    FP = "fp"
    LR = "lr"  # only for AARCH64

    def __str__(self) -> str:
        return self.value


REGISTER_MAP = {
    Arch.X86_64: {Reg.PC: "rip", Reg.SP: "rsp", Reg.FP: "rbp"},
    Arch.AARCH64: {Reg.PC: "pc", Reg.SP: "sp", Reg.FP: "x29", Reg.LR: "lr"},
}


def get_architecture() -> Arch:
    arch = platform.machine()
    if arch == "x86_64":
        return Arch.X86_64
    elif arch in ("aarch64", "arm64"):
        return Arch.AARCH64
    else:
        raise ValueError(f"Unsupported architecture: {arch}")


class DistributedBTCmd(gdb.Command):
    def __init__(self):
        gdb.Command.__init__(self, "dbt", gdb.COMMAND_STACK, gdb.COMPLETE_NONE)
        self.mi_cmd = dbt_mi_cmd

    def invoke(self, argument, from_tty):
        result = self.mi_cmd.invoke([])
        if "stack" in result:
            stacks = result["stack"]
            if isinstance(stacks, list):
                for stack in stacks:
                    filepath = stack["file"] if "file" in stack else ""
                    gdb.write(f"{stack['level']} {stack['func']} file:{filepath}\n")
            else:
                dbg(LogLevel.ERROR, "stack info is not a list\n")
        else:
            dbg(LogLevel.INFO, "no stack info presented")


def get_local_variables(frame: gdb.Frame) -> List[gdb.Symbol]:
    """Get all local variables (symbols) of the given frame."""
    if frame is None:
        print("No frame is currently selected.")
        return None

    local_vals: List[gdb.Symbol] = []
    # Iterate through the block for the selected frame
    # Blocks can contain symbols such as variables
    block = frame.block()
    while block:
        if block.is_global:
            break
        for symbol in block:
            # Check if the symbol is a variable
            if symbol.is_variable:
                local_vals.append(symbol)
        block = block.superblock
    return local_vals


def int_to_ip(ip_int: int) -> str:
    return socket.inet_ntoa(struct.pack("!I", ip_int))


# Function to fetch and print the global variable
def get_global_variable(
    var_name, to_print: bool = False, check_is_var: bool = True
) -> gdb.Value | None:
    try:
        var = gdb.lookup_symbol(var_name)[0]
        if var is None:
            if to_print:
                dbg(LogLevel.ERROR, f"No such global variable: {var_name}")
            return None
        # check_is_var is used for this specific case where the
        # globally defined variable is not recognized as a variable by gdb.
        is_var = True if (not check_is_var) else var.is_variable
        if var is not None and is_var:
            value = var.value()
            if to_print:
                dbg(LogLevel.INFO, f"Value of {var_name}: {value}")
            return value
        else:
            dbg(LogLevel.ERROR, f"No such global variable: {var_name}")
            return None
    except gdb.error as e:
        dbg(LogLevel.ERROR, f"Error accessing variable: {str(e)}")
        return None


class GetGlobalVarCommand(gdb.Command):
    """A custom command to fetch a global variable"""

    def __init__(self):
        super(GetGlobalVarCommand, self).__init__(
            "get-global-var", gdb.COMMAND_DATA, gdb.COMPLETE_SYMBOL
        )

    def invoke(self, argument, from_tty):
        args = gdb.string_to_argv(argument)
        if len(args) != 1:
            gdb.write("Usage: get-global-var variable_name\n")
        else:
            get_global_variable(args[0], to_print=True)


class DistributedBacktraceMICmd(gdb.MICommand):
    def __init__(self):
        super(DistributedBacktraceMICmd, self).__init__("-stack-list-distri-frames")

    def invoke(self, arguments) -> dict[str, object]:
        result = gdb.execute_mi("-stack-list-frames")

        frame = gdb.selected_frame()
        frames: List[gdb.Frame] = []
        while frame and frame.pc():
            frames.append(frame)
            frame = frame.older()

        remote_ip: Optional[int] = None
        local_ip: Optional[int] = None
        proclet_id: Optional[int] = None
        parent_rip: Optional[int] = None
        parent_rsp: Optional[int] = None
        parent_rbp: Optional[int] = None
        pid: Optional[int] = None

        is_remote_call = False

        for cur_frame in frames:
            curr_func = cur_frame.function()
            if curr_func and curr_func.name.startswith("DDB::Backtrace::extraction"):
                is_remote_call = True
                for sym in get_local_variables(cur_frame):
                    if sym.name == "meta":
                        val = sym.value(cur_frame)
                        remote_ip = int(val["meta"]["caller_comm_ip"])
                        pid = int(val["meta"]["pid"])
                        parent_rip = int(val["ctx"]["rip"])
                        parent_rsp = int(val["ctx"]["rsp"])
                        parent_rbp = int(val["ctx"]["rbp"])
                        break
            if is_remote_call:
                break
        dbg(
            LogLevel.DEBUG,
            f"ip: {remote_ip}, pid: {pid}, rip: {parent_rip}, rsp: {parent_rsp}, rbp: {parent_rbp}",
        )

        if not is_remote_call:
            return result

        ddb_meta = get_global_variable("ddb_meta", to_print=False, check_is_var=False)
        if ddb_meta:
            local_ip = int(ddb_meta["comm_ip"])
        else:
            dbg(LogLevel.DEBUG, "No ddb_meta is found")

        if remote_ip is None or local_ip is None:
            dbg(LogLevel.DEBUG, "Failed to find remote/local address")
            return result

        if parent_rip is None or parent_rsp is None:
            dbg(LogLevel.DEBUG, "Failed to find parent rip/rsp")
            return result

        backtrace_meta = {
            "remote_addr": {
                "ip": remote_ip,
            },
            "local_addr": {
                "ip": local_ip,
            },
            "caller_meta": {
                "rip": parent_rip,
                "rsp": parent_rsp,
                "rbp": parent_rbp,
                "pid": pid,
            },
        }
        result["bt_meta"] = backtrace_meta
        return result


saved_frame = None


class Registers:
    def __init__(self, rip, rsp, rbp):
        self.rip = rip
        self.rsp = rsp
        self.rbp = rbp

    def __str__(self):
        return f"rip: {self.rip:#x}, rsp: {self.rsp:#x}, rbp: {self.rbp:#x}"


def switch_context(regs: Registers) -> gdb.Frame:
    # switch to context
    saved_frame = gdb.selected_frame()
    gdb.parse_and_eval("$save_sp = $sp")
    gdb.parse_and_eval("$save_pc = $pc")
    gdb.parse_and_eval("$save_rbp = $rbp")
    # In GDB, assignments to sp must be done from the
    # top-most frame, so select frame 0 first.
    gdb.execute("select-frame 0")
    gdb.parse_and_eval("$sp = {0}".format(str(regs.rsp)))
    gdb.parse_and_eval("$pc = {0}".format(str(regs.rip)))
    gdb.parse_and_eval("$rbp = {0}".format(str(regs.rbp)))
    return saved_frame


def restore_context(saved_frame: Optional[gdb.Frame] = None):
    gdb.execute("select-frame 0")
    gdb.parse_and_eval("$pc = $save_pc")
    gdb.parse_and_eval("$sp = $save_sp")
    gdb.parse_and_eval("$rbp = $save_rbp")
    if saved_frame:
        saved_frame.select()


class SwitchContextMICmd(gdb.MICommand):
    def __init__(self) -> None:
        super(SwitchContextMICmd, self).__init__("-switch-context-custom")

    def invoke(self, arguments):
        try:
            reg_map = REGISTER_MAP[get_architecture()]
            reg_to_set = map(lambda reg_pair: tuple(reg_pair.split("=")), arguments)
            old_ctx: Dict[str, int] = {}
            for reg_alias, val in reg_to_set:
                try:
                    reg_real = reg_map[Reg(reg_alias)]
                except KeyError:
                    continue
                # A PC or stack write can make GDB reselect an older frame.
                # Always save and change the live register, never an unwound one.
                gdb.newest_frame().select()
                old_ctx[reg_alias] = int(gdb.parse_and_eval(f"${reg_real}"))
                gdb.parse_and_eval(f"${reg_real} = {val}")
            gdb.newest_frame().select()
            return {"message": "success", "old_ctx": old_ctx}
        except Exception as e:
            return {"message": "error", "old_ctx": {}, "error": str(e)}


class SwitchContextCmd(gdb.Command):
    def __init__(self):
        gdb.Command.__init__(self, "sctx", gdb.COMMAND_STACK, gdb.COMPLETE_NONE)

    def invoke(self, argument, from_tty):
        global sctx_mi_cmd
        argv = gdb.string_to_argv(argument)
        sctx_mi_cmd.invoke(argv)


class RestoreContextMICmd(gdb.MICommand):
    def __init__(self) -> None:
        super(RestoreContextMICmd, self).__init__("-rctx")

    def invoke(self, arguments):
        global saved_frame
        restore_context(saved_frame)


class RestoreContextCmd(gdb.Command):
    def __init__(self):
        gdb.Command.__init__(self, "rctx", gdb.COMMAND_STACK, gdb.COMPLETE_NONE)

    def invoke(self, argument, from_tty):
        global rctx_mi_cmd
        rctx_mi_cmd.invoke([])


class DistributedBacktraceInContextMICmd(gdb.MICommand):
    def __init__(self):
        super(DistributedBacktraceInContextMICmd, self).__init__(
            "-stack-list-distri-frames-ctx"
        )
        self.dbt_mi_cmd = dbt_mi_cmd

    def invoke(self, arguments):
        rip, rsp, rbp = arguments[0], arguments[1], arguments[2]
        saved_frame = switch_context(Registers(rip, rsp, rbp))

        tracestack = self.dbt_mi_cmd.invoke([])
        restore_context(saved_frame)
        return tracestack


class ShowCaladanThreadCmd(gdb.Command):
    "List all caladan threads."

    def __init__(self):
        gdb.Command.__init__(self, "info cldths", gdb.COMMAND_STACK, gdb.COMPLETE_NONE)

    def invoke(self, argument, from_tty):
        # args = gdb.string_to_argv(arg)
        count = 0
        saw_ptr = []
        vp = gdb.lookup_type("void").pointer()
        ks = gdb.parse_and_eval("ks")
        lb, up = ks.type.range()
        for i in range(lb, up + 1):
            ks_ptr = ks[i]
            if ks_ptr == 0 or ks_ptr in saw_ptr:
                continue
            else:
                saw_ptr.append(ks_ptr)
                th = ks_ptr.dereference()
                idx = int(th["kthread_idx"])
                rq = th["rq"]
                rq_lb, rq_up = rq.type.range()
                for j in range(rq_lb, rq_up + 1):
                    cldth_ptr = rq[j]
                    if cldth_ptr == 0 or cldth_ptr in saw_ptr:
                        continue
                    else:
                        saw_ptr.append(cldth_ptr)
                        cldth = cldth_ptr.dereference()
                        if cldth["nu_state"]["owner_proclet"] != 0:
                            print(f"kthread idx: {idx}; cldth idx: {count}")
                            print(f"\tptr: {cldth_ptr}")
                            print(f"\t{cldth}")
                            count += 1


def pc_to_int(pc):
    # python2 will not cast pc (type void*) to an int cleanly
    # instead python2 and python3 work with the hex string representation
    # of the void pointer which we can parse back into an int.
    # int(pc) will not work.
    try:
        # python3 / newer versions of gdb
        pc = int(pc)
    except gdb.error:
        # str(pc) can return things like
        # "0x429d6c <runtime.gopark+284>", so
        # chop at first space.
        pc = int(str(pc).split(None, 1)[0], 16)
    return pc


def check_field_exists(obj: gdb.Value, field_name: str) -> bool:
    """Check if a field exists in a gdb.Value object."""
    for field in obj.type.fields():
        if field.name == field_name:
            return True
    return False


class GetRemoteBTInfo(gdb.MICommand):
    def __init__(self):
        super().__init__("-get-remote-bt")

    def invoke(self, arguments) -> dict[str, object]:
        remote_ip: Optional[int] = -1
        proclet_id: Optional[int] = 0
        regs: Dict[str, int] = {}
        pid: Optional[int] = -1
        tid: Optional[int] = -1
        frame = gdb.selected_frame()
        frames: List[gdb.Frame] = []
        message = "failed"
        found = False
        try:
            while frame is not None and frame.is_valid():
                frames.append(frame)
                frame = frame.older()
            for cur_frame in frames:
                if found:
                    break
                curr_func = cur_frame.function()
                if curr_func and curr_func.name.startswith(
                    "DDB::Backtrace::extraction"
                ):
                    for sym in get_local_variables(cur_frame):
                        if sym.name == "meta":
                            val: gdb.Value = sym.value(cur_frame)
                            meta: gdb.Value = val["meta"]
                            remote_ip = int(meta["caller_comm_ip"])
                            if check_field_exists(meta, "proclet_id"):
                                proclet_id = int(meta["proclet_id"])
                            pid = int(meta["pid"])
                            tid = int(meta["tid"])
                            ctx_obj = val["ctx"]
                            if ctx_obj.type.code == gdb.TYPE_CODE_STRUCT:
                                for field in ctx_obj.type.fields():
                                    fname = field.name
                                    if fname is not None:
                                        fval = ctx_obj[fname]
                                        try:
                                            regs[fname] = int(fval)
                                        except Exception as e:
                                            dbg(
                                                LogLevel.ERROR,
                                                f"failed to convert {fname} (val = {fval}) to int. Error: {e}",
                                            )
                                    else:
                                        dbg(
                                            LogLevel.ERROR,
                                            f"field {str(field)} with no name?",
                                        )
                            else:
                                dbg(
                                    LogLevel.ERROR,
                                    f"ctx is not a struct, but {ctx_obj.type}",
                                )
                                break
                            message = "success"
                            found = True
                            break
            str_to_print = ""
            for reg, reg_val in regs.items():
                str_to_print += f"{reg}: {reg_val}, "
            dbg(LogLevel.DEBUG, f"Extracted meta: {str_to_print}")
        except Exception as e:
            dbg(LogLevel.ERROR, f"Error: {e}")
        result = gdb.execute_mi("-get-thread-ktid")
        if "error" in result:
            dbg(LogLevel.ERROR, f"Error: {result['error']}")
        ktid = result["ktid"] if ("ktid" in result) and (result["ktid"]) else -1
        return {
            "message": message,
            "metadata": {
                "caller_ctx": regs,
                "caller_meta": {
                    "pid": pid,
                    "tid": tid,
                    "ip": remote_ip,
                    "proclet_id": proclet_id if proclet_id else 0,
                },
                "local_meta": {"tid": ktid},
            },
        }


def scope_symbols(kind):
    """Enumerate declarations in the selected compilation unit, without values."""
    frame = gdb.selected_frame()
    try:
        block = frame.block()
    except RuntimeError:
        return []  # Assembly and stripped frames have no lexical scope.
    if kind not in ("statics", "globals"):
        raise gdb.GdbError("unknown variable scope")
    block = block.static_block if kind == "statics" else block.global_block
    symbols = {}
    for symbol in block:
        if not (symbol.is_variable or symbol.is_constant):
            continue
        # DWARF can contain duplicate declarations, especially header constants.
        # Never merge by name alone: different files/storage remain distinct.
        key = (
            symbol.symtab.fullname() if symbol.symtab else "",
            symbol.line, symbol.name, symbol.linkage_name,
            str(symbol.type), symbol.addr_class,
        )
        if key in symbols and (symbol.is_constant or symbols[key] == symbol):
            continue
        # Distinct storage with identical declaration metadata remains distinct.
        while key in symbols:
            key = key + (len(symbols),)
        symbols[key] = symbol
    return sorted(symbols.items(), key=lambda item: (item[1].name, item[0]))


def storage_path(expression):
    """Parse a bounded native lvalue path, never a general expression."""
    if len(expression) > 4096:
        raise ValueError("storage path too long")
    tokens = re.findall(r"\$ddb_scope_symbol|(?:::)?[A-Za-z_]\w*(?:::[A-Za-z_]\w*)*|0[xX][0-9a-fA-F]+|[0-9]+|->|\S", expression)
    if len(tokens) > 512:
        raise ValueError("storage path too deep")
    position = 0

    def take(expected=None):
        nonlocal position
        if position >= len(tokens):
            raise ValueError("incomplete storage path")
        token = tokens[position]
        if expected is not None and token != expected:
            raise ValueError("unsupported storage path")
        position += 1
        return token

    def integer():
        token = take()
        if not re.fullmatch(r"0[xX][0-9a-fA-F]+|[0-9]+", token):
            raise ValueError("literal index required")
        value = int(token, 16 if token.lower().startswith("0x") else 10)
        if value > (1 << 63) - 1:
            raise ValueError("index too large")
        return value

    def parse(depth=0):
        if depth > 64:
            raise ValueError("storage path too deep")
        token = take()
        if token == "*":
            return ("deref", parse(depth + 1))
        if token == "(":
            node = parse(depth + 1)
            take(")")
        elif token == "$ddb_scope_symbol":
            take("(")
            kind = integer()
            take(",")
            ordinal = integer()
            take(")")
            if kind not in (0, 1):
                raise ValueError("invalid native scope")
            node = ("scope", kind, ordinal)
        elif re.fullmatch(r"(?:::)?[A-Za-z_]\w*(?:::[A-Za-z_]\w*)*", token):
            node = ("symbol", token)
        else:
            raise ValueError("native symbol required")
        while position < len(tokens):
            operator = tokens[position]
            if operator in (".", "->"):
                take()
                field = take()
                if not re.fullmatch(r"[A-Za-z_]\w*", field):
                    raise ValueError("native field required")
                if operator == "->":
                    node = ("deref", node)
                node = ("field", node, field)
            elif operator == "[":
                take()
                index = integer()
                take("]")
                node = ("index", node, index)
            else:
                break
        return node

    result = parse()
    if position != len(tokens):
        raise ValueError("not a native lvalue path")
    return result


def storage_value(path):
    kind = path[0]
    if kind == "scope":
        symbols = scope_symbols("statics" if path[1] else "globals")
        return symbols[path[2]][1].value(gdb.selected_frame())
    if kind == "symbol":
        name = path[1]
        if name.startswith("::"):
            symbol = gdb.lookup_global_symbol(name[2:])
            implicit_this = False
        else:
            symbol, implicit_this = gdb.lookup_symbol(name)
        if implicit_this or symbol is None or not (
            symbol.is_variable or symbol.is_argument or symbol.is_constant
        ):
            raise ValueError("no native variable symbol")
        return symbol.value(gdb.selected_frame())
    value = storage_value(path[1])
    if value.type.strip_typedefs().code in (gdb.TYPE_CODE_REF, gdb.TYPE_CODE_RVALUE_REF):
        value = value.referenced_value()
    code = value.type.strip_typedefs().code
    if kind == "deref" and code == gdb.TYPE_CODE_PTR:
        return value.dereference()
    if kind == "field" and code in (gdb.TYPE_CODE_STRUCT, gdb.TYPE_CODE_UNION):
        return value[path[2]]
    if kind == "index" and code in (gdb.TYPE_CODE_ARRAY, gdb.TYPE_CODE_PTR):
        return value[path[2]]
    raise ValueError("no native storage for this path")


def storage_metadata(expression):
    try:
        address = storage_value(storage_path(expression)).address
        return {} if address is None else {"address": hex(int(address))}
    except (gdb.error, RuntimeError, ValueError, IndexError, TypeError):
        return {}


class ProbeSourceMICommand(gdb.MICommand):
    """Probe exact-path membership without canonicalizing the entire catalog."""

    def __init__(self):
        super().__init__("-ddb-probe-source")

    def invoke(self, arguments):
        if len(arguments) != 1 or not os.path.isabs(arguments[0]):
            raise gdb.GdbError("source probe requires one absolute debugger path")
        requested = arguments[0]
        try:
            result = gdb.execute_mi("-symbol-list-lines", requested)
        except gdb.error as error:
            # This native error specifically means lookup_symtab found no file.
            # Other failures, including localized/unrecognized diagnostics, are
            # inconclusive. Never turn an arbitrary debugger error into absence.
            status = "absent" if str(error) == "-symbol-list-lines: Unknown source file name." else "unknown"
            return {"files": [], "source_status": status}
        for entry in result["lines"]:
            if int(entry["line"]) == 0:
                continue
            location = gdb.find_pc_line(int(entry["pc"], 0))
            if location.symtab is not None:
                fullname = location.symtab.fullname()
                if fullname == requested:
                    return {"files": [{"fullname": fullname}], "source_status": "present"}
        # Files with debug information but no executable lines reach this path.
        # A full directory listing can still establish their membership.
        return {"files": [], "source_status": "unknown"}


class VariableCreateMICommand(gdb.MICommand):
    def __init__(self):
        super().__init__("-ddb-var-create")

    def invoke(self, arguments):
        result = gdb.execute_mi("-var-create", *arguments)
        if len(arguments) == 3 and arguments[1] == "*":
            result.update(storage_metadata(arguments[2]))
        return result


class VariableChildrenMICommand(gdb.MICommand):
    def __init__(self):
        super().__init__("-ddb-var-list-children")

    def invoke(self, arguments):
        result = gdb.execute_mi("-var-list-children", *arguments)
        if "--no-values" not in arguments:
            for child in result.get("children", []):
                try:
                    path = gdb.execute_mi("-var-info-path-expression", child["name"])
                    child.update(storage_metadata(path["path_expr"]))
                except (gdb.error, KeyError):
                    pass  # Synthetic pretty-printer children may lack a path.
        return result


class ScopeSymbolValue(gdb.Function):
    def __init__(self):
        super().__init__("ddb_scope_symbol")

    def invoke(self, statics, ordinal):
        symbols = scope_symbols("statics" if int(statics) else "globals")
        # Returning the native lvalue preserves its type and storage, including
        # TLS and anonymous types. GDB var-assign therefore edits the original.
        return symbols[int(ordinal)][1].value(gdb.selected_frame())


# Readers are debugger code, explicitly trusted and pinned by the operator.
_readers = {}


class InstallReader(gdb.MICommand):
    def __init__(self):
        super().__init__("-ddb-install-reader")

    def invoke(self, arguments):
        name, minimum, source = arguments
        if name in _readers or int(gdb.VERSION.split(".")[0]) < int(minimum):
            raise gdb.GdbError("Duplicate reader or unsupported GDB version")
        namespace = {"__name__": name}
        exec(compile(bytes.fromhex(source), name, "exec"), namespace)
        if not callable(namespace.get("read")):
            raise gdb.GdbError("Expected read(frame, path)")
        _readers[name] = namespace["read"]
        return {}


class ReadFieldsMICommand(gdb.MICommand):
    """Read integer leaves without evaluating text or calling inferior code."""

    def __init__(self):
        super().__init__("-ddb-read-fields")

    @staticmethod
    def members(struct, name, depth=0):
        # Generated messages often store their fields in an anonymous union.
        if depth > 4:
            raise gdb.GdbError("Too many anonymous members")
        for field in struct.fields():
            if not hasattr(field, "bitpos"):
                continue
            if field.name == name:
                yield (field,)
            elif not field.name and field.type.strip_typedefs().code in (
                gdb.TYPE_CODE_UNION, gdb.TYPE_CODE_STRUCT
            ):
                for path in ReadFieldsMICommand.members(field.type.strip_typedefs(), name, depth + 1):
                    yield (field,) + path

    @staticmethod
    def read(frame, path):
        parts = path.split(".")
        if len(parts) > 6 or not all(re.fullmatch(r"[a-zA-Z_][a-zA-Z_0-9]{0,63}", p) for p in parts):
            raise gdb.GdbError("Invalid field path")
        block = frame.block()
        while block is not None and not (block.is_static or block.is_global):
            matches = [s for s in block if s.name == parts[0] and (s.is_argument or s.is_variable)]
            if matches:
                break
            if block.function:
                raise gdb.GdbError("Missing frame variable")
            block = block.superblock
        else:
            raise gdb.GdbError("Missing frame variable")
        if len(matches) != 1:
            raise gdb.GdbError("Ambiguous frame variable")
        value = frame.read_var(matches[0])
        for member in parts[1:]:
            if value.type.strip_typedefs().code == gdb.TYPE_CODE_PTR:
                value = value.dereference()
            elif value.type.strip_typedefs().code in (gdb.TYPE_CODE_REF, gdb.TYPE_CODE_RVALUE_REF):
                value = value.referenced_value()
            struct = value.type.strip_typedefs()
            if struct.code != gdb.TYPE_CODE_STRUCT:
                raise gdb.GdbError("Expected a structure")
            fields = list(ReadFieldsMICommand.members(struct, member))
            if len(fields) != 1:
                raise gdb.GdbError("Missing or ambiguous member")
            for field in fields[0]:
                value = value[field]
        if value.type.strip_typedefs().code != gdb.TYPE_CODE_INT or value.type.sizeof > 8:
            raise gdb.GdbError("Expected an integer of at most 64 bits")
        return str(int(value))

    def invoke(self, arguments):
        frame = gdb.selected_frame()
        reader = self.read
        if len(arguments) > 1 and arguments[1].startswith("@"):
            reader = _readers[arguments[1][1:]]
            arguments = arguments[:1] + arguments[2:]
        if frame.level() != 0 or not 2 <= len(arguments) <= 9 or frame.name() != arguments[0]:
            raise gdb.GdbError("Expected named top frame and 1 to 8 paths")
        result = {"function": frame.name()}
        for index, path in enumerate(arguments[1:]):
            result[f"v{index}"] = str(reader(frame, path))
        return result


class ListScopeVariablesMICommand(gdb.MICommand):
    def __init__(self):
        super().__init__("-ddb-list-scope-variables")

    def invoke(self, arguments):
        kind, start, count = arguments
        start, count = int(start), int(count)
        if start < 0 or count < 0:
            raise gdb.GdbError("invalid scope page")
        symbols = scope_symbols(kind)
        names = {}
        locations = {}
        for key, symbol in symbols:
            names[symbol.name] = names.get(symbol.name, 0) + 1
            location = (symbol.name, key[0], key[1])
            locations[location] = locations.get(location, 0) + 1
        variables = []
        for offset, (key, symbol) in enumerate(symbols[start : start + count]):
            name = symbol.name
            if names[name] > 1:
                name += " @ {}:{}".format(key[0], key[1])
                if locations[(symbol.name, key[0], key[1])] > 1:
                    name += " [{}]".format(start + offset + 1)
            metadata = {"type": str(symbol.type)}
            # The last requested record is metadata-only continuation lookahead.
            if offset + 1 < count:
                root = None
                try:
                    expression = "$ddb_scope_symbol({}, {})".format(
                        int(kind == "statics"), start + offset
                    )
                    metadata = gdb.execute_mi("-var-create", "-", "*", expression)
                    metadata.update(storage_metadata(expression))
                    root = metadata["name"]
                except gdb.error:
                    metadata.update(value="<unavailable>", numchild=0)
                finally:
                    if root is not None:
                        gdb.execute_mi("-var-delete", root)
            metadata["name"] = name
            if symbol.symtab:
                filename = symbol.symtab.fullname().replace("\\", "\\\\").replace("'", "\\'")
                metadata["evaluate-name"] = "'{}'::{}".format(filename, symbol.name)
            variables.append(metadata)
        return {"variables": variables}


class ScopeVarCreateMICommand(gdb.MICommand):
    def __init__(self):
        super().__init__("-ddb-scope-var-create")

    def invoke(self, arguments):
        name, kind, ordinal = arguments
        if kind not in ("statics", "globals") or int(ordinal) < 0:
            raise gdb.GdbError("invalid scope symbol")
        expression = "$ddb_scope_symbol({}, {})".format(
            int(kind == "statics"), int(ordinal)
        )
        return gdb.execute_mi("-ddb-var-create", name, "*", expression)


class ListSignalsMICommand(gdb.MICommand):
    def __init__(self):
        super().__init__("-list-signals")

    def invoke(self, arguments) -> dict[str, object]:
        try:
            signals_list = self._get_all_signals()
            return {"signals": signals_list}
        except Exception as e:
            raise gdb.GdbError(str(e))

    def convert_bool_str(self, val: str) -> str:
        """
        Docstring for convert_bool_str

        :param val: "Yes" or "No" string
        :type val: str
        :return: "true" or "false" as str
        :rtype: str
        """
        return "true" if val.strip().lower() == "yes" else "false"

    def _get_all_signals(self):
        """Extract ALL signals from GDB's info signals output"""
        signals_list = []

        # Get the complete signal list from GDB
        output = gdb.execute("info signals", to_string=True)

        for line in output.splitlines():
            # print(line)
            line = line.strip()
            if (
                not line
                or line.startswith("Signal")
                or ((not line.startswith("SIG")) and (not line.startswith("EXC")))
            ):
                continue

            # Parse signal line
            # Format can be:
            # SIGNAME    Stop  Print  Pass  Description
            # Or for some signals:
            # SIGxx      Stop  Print  Pass  Description
            parts = line.split(None, -1)
            if len(parts) >= 4:
                signals_list.append(
                    {
                        "name": parts[0].strip(),
                        "stop": self.convert_bool_str(parts[1]),
                        "print": self.convert_bool_str(parts[2]),
                        "pass": self.convert_bool_str(parts[3]),
                        "desc": parts[4].strip() if len(parts) > 4 else "",
                    }
                )
        return signals_list


class GetLockStateMI(gdb.MICommand):
    """A custom command to fetch the lock state (MI)"""

    def __init__(self):
        super().__init__("-get-lock-state")

    def invoke(self, arguments) -> dict[str, object] | None:
        ddb_shared: gdb.Value | None = get_global_variable(
            "ddb_shared", to_print=True, check_is_var=False
        )
        if not ddb_shared:
            dbg(LogLevel.ERROR, "didn't find ddb_shared")
            return {}

        thread_infos = ddb_shared["ddb_thread_infos"]
        lowners = ddb_shared["ddb_lowners"]

        # Parse thread infos array
        thread_max_count = int(ddb_shared["ddb_max_idx"])
        thread_data = []
        for i in range(thread_max_count):
            info = thread_infos[i]
            if info["valid"]:
                wbuf = info["wbuf"]
                wbuf_len = wbuf["max_n"]
                wait_entries = wbuf["wait_entries"]
                wait_buf = []
                for j in range(wbuf_len):
                    wait_ent = wait_entries[j]
                    if wait_ent["valid"]:
                        wait_buf.append(
                            {
                                "type": int(wait_ent["type"]),
                                "id": int(wait_ent["identifier"]),
                            }
                        )

                thread_data.append(
                    {
                        "tid": int(info["id"]),
                        "fsbase": int(info["fsbase"]),
                        "stackbase": int(info["stackbase"]),
                        "wait": wait_buf,
                    }
                )

        from pprint import pprint

        # pprint(thread_data)
        # Parse lock states array
        lock_max_count = int(lowners["max_n"])
        lock_data = []
        for i in range(lock_max_count):
            lock = lowners["lowner_entries"][i]
            if lock["valid"]:
                lock_data.append(
                    {"lid": int(lock["lid"]), "owner_tid": int(lock["owner_tid"])}
                )
        return {"thread_info": thread_data, "lock_info": lock_data}

        # pprint(lock_data)


class GetLockState(gdb.Command):
    """A custom command to fetch the lock state"""

    def __init__(self):
        super(GetLockState, self).__init__(
            "get-lock-state", gdb.COMMAND_DATA, gdb.COMPLETE_SYMBOL
        )

    def invoke(self, argument, from_tty):
        from pprint import pprint

        global get_lock_state_cmd_mi
        r = get_lock_state_cmd_mi.invoke([])
        pprint(r)


def get_thread_tid(thread: gdb.InferiorThread | None = None):
    """Get kernel thread ID (LWP) for a given thread or current thread"""
    try:
        if thread is None:
            thread = gdb.selected_thread()
        if thread is None:
            return None

        # Get thread info string which contains LWP
        thread_info = thread.ptid
        # PTID is a tuple of (pid, lwpid, tid)
        # For Linux threads, lwpid is the kernel thread ID
        return thread_info[1]
    except gdb.error:
        return None


class GetThreadKtid(gdb.Command):
    """Command to print kernel thread ID for current or specified thread
    Usage: thread-tid [thread_num]"""

    def __init__(self):
        super(GetThreadKtid, self).__init__("get-thread-ktid", gdb.COMMAND_DATA)

    def invoke(self, argument, from_tty):
        global get_thrd_ktid_cmd_mi
        result = get_thrd_ktid_cmd_mi.invoke([argument] if argument else [])
        if "error" in result:
            dbg(LogLevel.ERROR, f"Error: {result['error']}")
        else:
            dbg(
                LogLevel.INFO,
                f"Kernel thread ID (LWP) for thread {result['thrd_num']}: {result['ktid']}",
            )


class GetThreadKtidMI(gdb.MICommand):
    """MI Command to print kernel thread ID for current or specified thread
    Usage: thread-tid [thread_num]"""

    def __init__(self):
        super().__init__("-get-thread-ktid")

    def invoke(self, arguments) -> dict[str, object]:
        result: Dict[str, object] = {"ktid": None}
        try:
            if arguments and arguments[0]:
                # If thread number specified, find that thread
                thread_num = int(arguments[0])
                thread = None
                for t in gdb.selected_inferior().threads():
                    if t.num == thread_num:
                        thread = t
                        break
                if thread is None:
                    result["error"] = f"Thread {thread_num} not found"
                    return result
            else:
                thread = gdb.selected_thread()
                if thread is None:
                    result["error"] = "No thread selected"
                    return result

            tid = get_thread_tid(thread)
            if tid is not None:
                result["ktid"] = tid
                result["thrd_num"] = thread.num
                # print(f"Kernel thread ID (LWP) for thread {thread.num}: {tid}")
            else:
                result["error"] = "Failed to get kernel thread ID"
        except ValueError:
            result["error"] = "Invalid thread number"
        except gdb.error as e:
            result["error"] = str(e)
            dbg(LogLevel.ERROR, f"Error: {str(e)}")
        return result


pause_start_time: Optional[int] = None
accumulated_time = 0.0


def stop_handler(event: gdb.StopEvent):
    global pause_start_time
    pause_start_time = time.perf_counter_ns()
    dbg(LogLevel.DEBUG, f"pause detected, ts (ns) at pause: {pause_start_time}")


gdb.events.stop.connect(stop_handler)


def sync_pause_time(
    on_finish: Callable[[], dict[str, object]] | None = None,
) -> dict[str, object]:
    global pause_start_time, accumulated_time
    faketime_ptr = find_env_variable("FAKETIME")
    if faketime_ptr is None:
        dbg(LogLevel.DEBUG, "Time sync is skipped due to FAKETIME not present.")
        return on_finish() if on_finish else {}

    no_cache_ptr = find_env_variable(FAKETIME_NO_CACHE_NAME)
    no_cache_entry = read_c_string(no_cache_ptr) if no_cache_ptr is not None else ""
    if no_cache_entry != f"{FAKETIME_NO_CACHE_NAME}={FAKETIME_NO_CACHE_VALUE}":
        raise gdb.GdbError(
            "cannot synchronize FAKETIME: the inferior must be started with "
            f"FAKETIME_NO_CACHE=1 (observed {no_cache_entry!r})"
        )

    if pause_start_time is None:
        raise gdb.GdbError("cannot synchronize FAKETIME: no debugger pause is active")
    curr_ts_ns = time.perf_counter_ns()
    if pause_start_time > curr_ts_ns:
        raise gdb.GdbError("cannot synchronize FAKETIME: pause clock moved backwards")

    pause_duration_s = (curr_ts_ns - pause_start_time) / 1e9
    candidate_accumulated_time = round(accumulated_time + pause_duration_s, 9)
    # Preserve the reserved numeric width instead of shortening the C string
    # and losing capacity when the accumulated pause crosses a digit boundary.
    width = len(read_c_string(faketime_ptr)) - len("FAKETIME=-")
    faketime_value = "-" + f"{candidate_accumulated_time:.9f}".zfill(width)
    modify_env_variable("FAKETIME", faketime_value, faketime_ptr)

    accumulated_time = candidate_accumulated_time
    pause_start_time = None
    ret = on_finish() if on_finish else {}
    if ret is None:
        ret = {}
    ret["faketime"] = f"FAKETIME={faketime_value}"
    return ret


class RecordTimeAndContinueMiCommand(gdb.MICommand):
    def __init__(self):
        super(RecordTimeAndContinueMiCommand, self).__init__(
            "-record-time-and-continue"
        )

    def invoke(self, arguments):
        return sync_pause_time(
            on_finish=lambda: gdb.execute_mi("-exec-continue", *arguments)
        )


class RecordTimeAndNextMiCommand(gdb.MICommand):
    def __init__(self):
        super(RecordTimeAndNextMiCommand, self).__init__("-record-time-and-next")

    def invoke(self, arguments):
        return sync_pause_time(
            on_finish=lambda: gdb.execute_mi("-exec-next", *arguments)
        )


class RecordTimeAndStepMiCommand(gdb.MICommand):
    def __init__(self):
        super(RecordTimeAndStepMiCommand, self).__init__("-record-time-and-step")

    def invoke(self, arguments):
        return sync_pause_time(
            on_finish=lambda: gdb.execute_mi("-exec-step", *arguments)
        )


class RecordTimeAndFinishMiCommand(gdb.MICommand):
    def __init__(self):
        super(RecordTimeAndFinishMiCommand, self).__init__("-record-time-and-finish")

    def invoke(self, arguments):
        return sync_pause_time(
            on_finish=lambda: gdb.execute_mi("-exec-finish", *arguments)
        )


class RecordTimeAndContinueCommand(gdb.Command):
    def __init__(self):
        super(RecordTimeAndContinueCommand, self).__init__(
            "record-time-and-continue", gdb.COMPLETE_COMMAND
        )

    def invoke(self, argument, from_tty):
        global record_time_and_continue_mi
        record_time_and_continue_mi.invoke([argument] if argument else [])


class InterruptIfRunningMICommand(gdb.MICommand):
    def __init__(self):
        super(InterruptIfRunningMICommand, self).__init__("-exec-interrupt-if-running")

    def invoke(self, arguments) -> dict[str, object]:
        # Here, we assume:
        #   1. all stop mode is used.
        #   2. only one inferior (process) is being debugged.
        try:
            inferior = gdb.selected_inferior()
            if not inferior:
                raise gdb.GdbError("No inferior found")
            if not any(thread.is_running() for thread in inferior.threads()):
                return {"message": "Process not running, no interrupt sent"}
            if self._request_remote_stop(inferior):
                return {"message": "Interrupt requested"}
            result = gdb.execute_mi("-exec-interrupt", *arguments)
            return {"message": "Interrupt requested", "result": result}
        except gdb.error as exc:
            # A returned dict would encode the error as a successful MI reply.
            raise gdb.GdbError(str(exc)) from exc

    @staticmethod
    def _request_remote_stop(inferior) -> bool:
        # GdbPipe enables target non-stop while GDB remains all-stop.
        # vCtrlC can acknowledge a failed kill(-pid, SIGINT), notably for
        # PID 1. Ask the stub to stop only this inferior's threads.
        connection = getattr(inferior, "connection", None)
        if not hasattr(connection, "send_packet") or connection.type != "remote":
            return False
        actions = connection.send_packet("vCont?") or b""
        if b"t" not in actions.split(b";"):
            return False
        if inferior.pid <= 0:
            raise gdb.GdbError("Missing remote process ID")
        reply = connection.send_packet(f"vCont;t:p{inferior.pid:x}.-1")
        if reply != b"OK":
            raise gdb.GdbError("Remote process stop rejected")
        # DDB still waits for the asynchronous stop notification.
        return True


def find_environ_ptr():
    try:
        # Symbol lookup is independent of the selected frame's source
        # language. In particular, GDB 15 parses expressions as Rust while
        # stopped in Rust code, where the C cast "(char**)environ" is invalid.
        try:
            environ_symbol = gdb.lookup_global_symbol("environ")
            if environ_symbol is None:
                environ_symbol = gdb.lookup_global_symbol("__environ")
            if environ_symbol is not None:
                environ_addr = environ_symbol.value()
                if environ_addr is not None and int(environ_addr) != 0:
                    return environ_addr
        except Exception as e:
            dbg(
                LogLevel.DEBUG,
                f"Global lookup of 'environ' failed, trying alternative methods. Error: {e}",
            )

        # Fallback to parsing info variables
        symbols = gdb.execute("info variables environ", to_string=True)
        for line in symbols.split("\n"):
            if line.strip().endswith(" environ"):
                try:
                    addr_str = line.split()[0]
                    storage_addr = gdb.Value(int(addr_str, 16))
                    char_ptr_t = gdb.lookup_type("char").pointer()
                    environ_storage_t = char_ptr_t.pointer().pointer()
                    return storage_addr.cast(environ_storage_t).dereference()
                except Exception as e:
                    dbg(
                        LogLevel.ERROR,
                        f"Failed to parse address from line '{line}': {e}",
                    )
                    continue
        return None

    except Exception as e:
        dbg(LogLevel.ERROR, f"Error finding environ: {e}")
        return None


def read_c_string(value: gdb.Value) -> str:
    return value.string().split("\0", 1)[0]


def find_env_variable(env_name: str) -> gdb.Value | None:
    """
    Searches for an environment variable by name.
    Args:
        env_name (str): The name of the environment variable to search for.
    Returns:
        gdb.Value | None: A gdb.Value pointer to the environment variable string (e.g., "VAR=value") if found,
        or None if the variable is not found or an error occurs.
    Notes:
        - This function relies on the presence of a valid environment pointer, which is obtained via find_environ_ptr().
        - The returned pointer refers to the environment string in the target process's memory.
    """
    environ_ptr = find_environ_ptr()
    if not environ_ptr:
        dbg(LogLevel.ERROR, "Could not find environ pointer")
        return None

    try:
        # Cast environ pointer to char**
        char_ptr_t = gdb.lookup_type("char").pointer()
        char_ptr_ptr_t = char_ptr_t.pointer()
        environ_ptr = environ_ptr.cast(char_ptr_ptr_t)

        for idx in range(4096):
            # Get pointer to current environment string
            env_str_ptr = environ_ptr[idx]

            # Check for end of environ array
            if int(env_str_ptr) == 0:
                break

            # Convert to string safely
            env_str = read_c_string(env_str_ptr)

            if env_str.startswith(f"{env_name}="):
                return env_str_ptr
    except Exception as e:
        dbg(LogLevel.ERROR, f"Error find environment variable: {e}")
        return None

    dbg(LogLevel.ERROR, f"Environment variable '{env_name}' not found")
    return None


def modify_env_variable(env_name, new_value, env_var_ptr=None) -> None:
    env_var_ptr = env_var_ptr or find_env_variable(env_name)
    if env_var_ptr is None:
        raise gdb.GdbError(
            f"cannot synchronize FAKETIME: environment variable '{env_name}' not found"
        )
    try:
        # Convert to string safely
        env_str = read_c_string(env_var_ptr)

        # Create new string
        new_env_str = f"{env_name}={new_value}"
        if len(new_env_str) > len(env_str):
            raise gdb.GdbError(
                "cannot synchronize FAKETIME: existing environment buffer is too small"
            )

        # Get the string buffer address
        env_var_addr = int(env_var_ptr)

        dbg(
            LogLevel.DEBUG,
            f"Modifying environment variable '{env_name}' at address {env_var_addr:#x} from '{env_str}' to '{new_env_str}'",
        )
        encoded = (new_env_str + "\0").encode("utf-8")
        inferior = gdb.selected_inferior()
        inferior.write_memory(env_var_addr, encoded)
        written = inferior.read_memory(env_var_addr, len(encoded)).tobytes()
        if written != encoded:
            raise gdb.GdbError(
                "failed to synchronize FAKETIME: read-after-write verification failed"
            )
    except gdb.GdbError:
        raise
    except Exception as e:
        raise gdb.GdbError(f"failed to synchronize FAKETIME: {e}") from e


def configure_faketime_launch_environment():
    if os.environ.get("FAKETIME") is None:
        return
    gdb.execute(f"set environment FAKETIME {FAKETIME_INITIAL_VALUE}", to_string=True)
    gdb.execute(
        f"set environment {FAKETIME_NO_CACHE_NAME} {FAKETIME_NO_CACHE_VALUE}",
        to_string=True,
    )


configure_faketime_launch_environment()


GetGlobalVarCommand()
get_lock_state_cmd_mi = GetLockStateMI()
get_lock_state_cmd = GetLockState()

get_thrd_ktid_cmd_mi = GetThreadKtidMI()
get_thrd_ktid_cmd = GetThreadKtid()

dbt_mi_cmd = DistributedBacktraceMICmd()
DistributedBacktraceInContextMICmd()
dbt_cmd = DistributedBTCmd()

sctx_mi_cmd = SwitchContextMICmd()
sctx_cmd = SwitchContextCmd()
rctx_mi_cmd = RestoreContextMICmd()
rctx_cmd = RestoreContextCmd()
GetRemoteBTInfo()
ShowCaladanThreadCmd()

record_time_and_continue_mi = RecordTimeAndContinueMiCommand()
RecordTimeAndContinueCommand()
RecordTimeAndNextMiCommand()
RecordTimeAndStepMiCommand()
RecordTimeAndFinishMiCommand()

ListSignalsMICommand()
InterruptIfRunningMICommand()

ScopeSymbolValue()
InstallReader()
ReadFieldsMICommand()
ListScopeVariablesMICommand()
ScopeVarCreateMICommand()
VariableCreateMICommand()
VariableChildrenMICommand()
ProbeSourceMICommand()
