"""Keep Itanium unwinding within small LLVM adapters for direct host invokes.

The L++ function owns a landing-pad slot in its checked frame. Each adapter
returns normally to L++ on both edges. Its native selector is local to the
adapter, so translate it to a stable ID before testing catch clauses in L++.
"""
import re


_PAD = r"(?m)^([\w.]+):[^\n]*\n\s*(%[\w.]+) = landingpad \{ ptr, i32 \}((?:\n +(?:cleanup|catch ptr [@\w.]+))+)"
_INVOKE = (r"(?m)^  (?:(%[\w.]+) = )?invoke (.+)\n +"
           r"to label %([\w.]+) unwind label %([\w.]+)")
_PAIR = "{ ptr, i32 }"


def lower_exceptions(source, uid):
    if "invoke " not in source:
        return source, ""
    declarations = {"declare i32 @__gxx_personality_v0(...)",
                    "declare i32 @llvm.eh.typeid.for(ptr)"}
    adapters = []
    imports = []
    ids = {}
    externs = set(re.findall(r"^declare .*?@(\w+)\(", source, re.M))

    def type_id(symbol):
        if symbol != "null":
            declarations.add(f"{symbol} = external constant ptr")
        return ids.setdefault(symbol, len(ids) + 1)

    def function(match):
        header, body = match.groups()
        if "invoke " not in body:
            return match[0]
        pads = {}
        for label, _, clauses in re.findall(_PAD, body):
            pads[label] = re.findall("catch ptr ([@\\w.]+)", clauses)
        slot = "%c2.exception"
        # Insert before the first instruction, after any explicit entry label.
        body = re.sub(r"(?m)^  (?=\S)", f"  {slot} = alloca {_PAIR}, align 8\n  ", body, count=1)

        def invoke(m):
            lhs, call, normal, unwind = m.groups()
            # Keep variadic calls on the translated va_list path.
            if " @printf(" in call or " @fprintf(" in call:
                return f"  {lhs + ' = ' if lhs else ''}call {call}\n  br label %{normal}"
            parsed = re.fullmatch(r"void @(\w+)\((.*)\)(?: #\d+)?", call)
            if not parsed or parsed[1] not in externs or unwind not in pads:
                raise ValueError(f"unsupported C++ invoke: {call}")
            name, params = parsed.groups()
            index = len(adapters)
            wrapper = f"c2eh_{uid}_{index}"
            inputs, formals, actuals, types = [f"ptr {slot}"], ["ptr %pad"], [], []
            for i, param in enumerate(params.split(", ") if params else []):
                ty, value = param.split()[0], param.split()[-1]
                if ty not in ("ptr", "i32", "i64", "double") or "(" in value:
                    raise ValueError(f"unsupported exception argument: {param}")
                types.append(ty)
                # __cxa_throw calls the native exception object's destructor.
                if name == "__cxa_throw" and i == 2 and value != "null":
                    if not value.startswith("@") or value[1:] not in externs:
                        raise ValueError("throw requires a native exception destructor")
                    declarations.add(f"declare void {value}(ptr)")
                    actuals.append(f"ptr {value}")
                else:
                    inputs.append(f"{ty} {value}")
                    formals.append(f"{ty} %a{i}")
                    actuals.append(f"{ty} %a{i}")
            declarations.add(f"declare void @{name}({', '.join(types)})")
            imports.append(f"declare i1 @{wrapper}({', '.join(p.split()[0] for p in inputs)})")
            code = [f"define i1 @{wrapper}({', '.join(formals)}) personality ptr @__gxx_personality_v0 {{",
                    f"  invoke void @{name}({', '.join(actuals)}) to label %ok unwind label %caught",
                    "ok:", "  ret i1 false", "caught:",
                    f"  %pair = landingpad {_PAIR} cleanup"]
            catches = pads[unwind]
            code += [f"    catch ptr {symbol}" for symbol in catches]
            code.append(f"  %sel = extractvalue {_PAIR} %pair, 1")
            mapped = "0"
            for j, symbol in enumerate(catches):
                code += [f"  %id{j} = call i32 @llvm.eh.typeid.for(ptr {symbol})",
                         f"  %is{j} = icmp eq i32 %sel, %id{j}",
                         f"  %mapped{j} = select i1 %is{j}, i32 {type_id(symbol)}, i32 {mapped}"]
                mapped = f"%mapped{j}"
            code += [f"  %result = insertvalue {_PAIR} %pair, i32 {mapped}, 1",
                     f"  store {_PAIR} %result, ptr %pad", "  ret i1 true", "}"]
            adapters.append("\n".join(code))
            return (f"  %c2.threw{index} = call i1 @{wrapper}({', '.join(inputs)})\n"
                    f"  br i1 %c2.threw{index}, label %{unwind}, label %{normal}")

        body = re.sub(_INVOKE, invoke, body)
        body = re.sub(_PAD, lambda m: f"{m[1]}:\n  {m[2]} = load {_PAIR}, ptr {slot}", body)
        body = re.sub(r"call i32 @llvm.eh.typeid.for\(ptr (@\w+)\).*",
                      lambda m: f"add i32 0, {type_id(m[1])}", body)
        body = re.sub(r"(?m)^  resume \{ ptr, i32 \} (%[\w.]+)$",
                      r"  %c2.unwinding = extractvalue { ptr, i32 } \1, 0\n"
                      r"  call void @_Unwind_Resume(ptr %c2.unwinding)\n  unreachable", body)
        if re.search(r"(?m)^  .*\b(invoke|landingpad|resume) ", body):
            raise ValueError("unsupported exception control flow")
        return header + body + "}"

    source = re.sub(r"(?ms)^(define [^\n]+\{\n)(.*?)^}", function, source)
    if "@_Unwind_Resume(" in source and "_Unwind_Resume" not in externs:
        imports.append("declare void @_Unwind_Resume(ptr)")
    return source + "\n".join(imports) + "\n", "\n".join(sorted(declarations) + adapters)
