"""Lower C++ Itanium exceptions for c2lpp translated units.

Uses a thread-local SJLJ handler stack backed by real libstdc++ __cxa_throw,
__cxa_begin_catch/__cxa_end_catch, and std::type_info::__do_catch so arbitrary
user invokes, RAII destructor unwinding, custom polymorphic exceptions, and
cross-TU throws all work across translated frames without DWARF LSDA tables,
while native extern invokes (e.g. __cxa_bad_cast, libstdc++ throws) still
bridge through small Clang-compiled Itanium adapters.
"""
import re


_PAD = (r"(?m)^([\w.]+):[^\n]*\n"
        r"\s*(%[\w.]+) = landingpad \{ ptr, i32 \}((?:\n +(?:cleanup|catch ptr [@\w.]+))+)")
_INVOKE = (r"(?m)^  (?:(%[\w.]+) = )?invoke (.+)\n +"
           r"to label %([\w.]+) unwind label %([\w.]+)")
_PAIR = "{ ptr, i32 }"


def _count_unnamed_params(header):
    m = re.search(r"@[\w.]+\(([^)]*)\)", header)
    if not m or not m[1].strip():
        return 0
    cnt = 0
    for p in m[1].split(","):
        toks = p.strip().split()
        if not toks or toks[-1] == "...":
            continue
        if not toks[-1].startswith("%"):
            cnt += 1
        elif re.fullmatch(r"%\d+", toks[-1]):
            cnt += 1
    return cnt


def _rewrite_phi_preds(body, rewrites):
    if not rewrites:
        return body
    by_target = {}
    for target, old_bb, new_bb in rewrites:
        by_target.setdefault(target, []).append((old_bb, new_bb))

    lines = body.splitlines(keepends=True)
    out = []
    cur_label = None
    in_phis = False
    for ln in lines:
        lm = re.match(r"^([\w.]+):", ln)
        if lm:
            cur_label = lm[1]
            in_phis = True
            out.append(ln)
            continue
        if in_phis and cur_label in by_target and " = phi " in ln:
            for old_bb, new_bb in by_target[cur_label]:
                ln = re.sub(
                    r"(,\s*)%" + re.escape(old_bb) + r"(\s*\])",
                    r"\1%" + new_bb + r"\2",
                    ln,
                )
            out.append(ln)
            continue
        if ln.strip() and not ln.strip().startswith(";"):
            in_phis = False
        out.append(ln)
    return "".join(out)


def lower_exceptions(source, uid):
    if not any(k in source for k in ("invoke ", "@__cxa_throw(", "@__cxa_rethrow(", "@__cxa_begin_catch(")):
        return source, ""

    declarations = {
        "declare i32 @__gxx_personality_v0(...)",
        "declare i32 @llvm.eh.typeid.for(ptr)",
        "declare void @_c2lpp_eh_trigger_pad(ptr, ptr, i32)",
    }
    adapters = []
    imports = set()
    ids = {}
    externs = set(re.findall(r"^declare .*?@(\w+)\(", source, re.M))
    external_globals = set(re.findall(r"^(@[\w.]+)\s*=\s*external\b", source, re.M))

    def type_id(symbol):
        return ids.setdefault(symbol, len(ids) + 1)

    def rewrite_plain_eh_calls(text):
        if "@__cxa_throw(" in text:
            text = re.sub(r"\b(?:tail |musttail )?call void @__cxa_throw\(",
                          "call void @_c2lpp_eh_throw(", text)
            imports.add("declare void @_c2lpp_eh_throw(ptr, ptr, ptr)")
        if "@__cxa_rethrow(" in text:
            text = re.sub(r"\b(?:tail |musttail )?call void @__cxa_rethrow\(",
                          "call void @_c2lpp_eh_rethrow(", text)
            imports.add("declare void @_c2lpp_eh_rethrow()")
        if "@__cxa_begin_catch(" in text:
            text = re.sub(r"\b(?:tail |musttail )?call ptr @__cxa_begin_catch\(",
                          "call ptr @_c2lpp_eh_begin_catch(", text)
            imports.add("declare ptr @_c2lpp_eh_begin_catch(ptr)")
        return text

    resume_counter = [0]

    def function(match):
        header, body = match.groups()
        if "invoke " not in body:
            return header + rewrite_plain_eh_calls(body) + "}"

        pads = {}
        for label, _, clauses in re.findall(_PAD, body):
            has_cleanup = 1 if "cleanup" in clauses else 0
            catches = re.findall(r"catch ptr ([@\w.]+)", clauses)
            pads[label] = (has_cleanup, catches)

        slot = "%c2.exception"
        frame = "%c2.eh.frame"
        tis_slot = "%c2.eh.tis"
        sels_slot = "%c2.eh.sels"
        entry_allocas = (
            f"  {slot} = alloca {_PAIR}, align 8\n"
            f"  {frame} = alloca [512 x i8], align 16\n"
            f"  {tis_slot} = alloca [16 x ptr], align 8\n"
            f"  {sels_slot} = alloca [16 x i32], align 4\n"
        )
        body = re.sub(r"(?m)^  (?=\S)", entry_allocas + "  ", body, count=1)

        imports.add("declare ptr @_c2lpp_eh_push(ptr, ptr, i32, i32, ptr, ptr)")
        imports.add("declare void @_c2lpp_eh_pop(ptr)")
        imports.add("declare i32 @_setjmp(ptr)")

        entry_bb = str(_count_unnamed_params(header))
        phi_rewrites = []
        inv_counter = [0]

        def current_bb_before(pos, text):
            last = None
            for lm in re.finditer(r"(?m)^([\w.]+):", text[:pos]):
                last = lm[1]
            return last if last is not None else entry_bb

        def emit_invoke(m):
            lhs, call, normal, unwind = m.groups()
            if unwind not in pads:
                raise ValueError(f"unsupported C++ invoke (missing landingpad %{unwind}): {call}")
            has_cleanup, catches = pads[unwind]
            idx = inv_counter[0]
            inv_counter[0] += 1
            cur_bb = current_bb_before(m.start(), body)
            cont_bb = f"c2.inv.{idx}"
            phi_rewrites.append((normal, cur_bb, cont_bb))

            # Populate catch typeinfo & selector tables for this invoke's landingpad.
            setup = []
            eff_catches = catches[:16]
            for j, sym in enumerate(eff_catches):
                tid = type_id(sym)
                ptr_val = "null" if sym == "null" else sym
                setup.append(f"  %c2.tip.{idx}.{j} = getelementptr inbounds [16 x ptr], ptr {tis_slot}, i64 0, i64 {j}")
                setup.append(f"  store ptr {ptr_val}, ptr %c2.tip.{idx}.{j}, align 8")
                setup.append(f"  %c2.slp.{idx}.{j} = getelementptr inbounds [16 x i32], ptr {sels_slot}, i64 0, i64 {j}")
                setup.append(f"  store i32 {tid}, ptr %c2.slp.{idx}.{j}, align 4")
            setup.append(
                f"  %c2.jb.{idx} = call ptr @_c2lpp_eh_push(ptr {frame}, ptr {slot}, "
                f"i32 {has_cleanup}, i32 {len(eff_catches)}, ptr {tis_slot}, ptr {sels_slot})"
            )
            setup.append(f"  %c2.sj.{idx} = call i32 @_setjmp(ptr %c2.jb.{idx})")
            setup.append(f"  %c2.uw.{idx} = icmp ne i32 %c2.sj.{idx}, 0")
            setup.append(f"  br i1 %c2.uw.{idx}, label %{unwind}, label %{cont_bb}")
            setup.append(f"{cont_bb}:")

            # Direct __cxa_throw / __cxa_rethrow route straight into our SJLJ EH runtime.
            if re.match(r"void @__cxa_throw\(", call):
                rewritten_call = re.sub(r"^void @__cxa_throw\(", "void @_c2lpp_eh_throw(", call)
                imports.add("declare void @_c2lpp_eh_throw(ptr, ptr, ptr)")
                setup.append(f"  call {rewritten_call}")
                setup.append(f"  call void @_c2lpp_eh_pop(ptr {frame})")
                setup.append(f"  br label %{normal}")
                return "\n".join(setup)
            if re.match(r"void @__cxa_rethrow\(", call):
                imports.add("declare void @_c2lpp_eh_rethrow()")
                setup.append("  call void @_c2lpp_eh_rethrow()")
                setup.append(f"  call void @_c2lpp_eh_pop(ptr {frame})")
                setup.append(f"  br label %{normal}")
                return "\n".join(setup)

            # For simple external void C++ calls whose catch types are all external
            # (e.g. __cxa_bad_cast, std::runtime_error::runtime_error), also wrap in
            # a small native Itanium adapter so throws inside libstdc++.so are caught
            # and delivered to the exact same SJLJ frame.
            parsed = re.fullmatch(r"void @(\w+)\((.*)\)(?: #\d+)?", call)
            can_adapt = False
            if (
                parsed
                and parsed[1] in externs
                and parsed[1] not in ("__cxa_end_catch", "printf", "fprintf")
                and all(s == "null" or s in external_globals for s in eff_catches)
            ):
                name, params = parsed.groups()
                inputs, formals, actuals, types = [f"ptr {frame}"], ["ptr %frame"], [], []
                can_adapt = True
                for i, param in enumerate(params.split(", ") if params else []):
                    ty, value = param.split()[0], param.split()[-1]
                    if ty not in ("ptr", "i32", "i64", "double") or "(" in value:
                        can_adapt = False
                        break
                    types.append(ty)
                    inputs.append(f"{ty} {value}")
                    formals.append(f"{ty} %a{i}")
                    actuals.append(f"{ty} %a{i}")
                if can_adapt:
                    aidx = len(adapters)
                    wrapper = f"c2eh_{uid}_{aidx}"
                    declarations.add(f"declare void @{name}({', '.join(types)})")
                    imports.add(f"declare void @{wrapper}({', '.join(p.split()[0] for p in inputs)})")
                    code = [
                        f"define void @{wrapper}({', '.join(formals)}) personality ptr @__gxx_personality_v0 {{",
                        f"  invoke void @{name}({', '.join(actuals)}) to label %ok unwind label %caught",
                        "ok:",
                        "  ret void",
                        "caught:",
                        f"  %pair = landingpad {_PAIR} cleanup",
                    ]
                    for sym in eff_catches:
                        if sym != "null":
                            declarations.add(f"{sym} = external constant ptr")
                        code.append(f"    catch ptr {sym}")
                    code.append(f"  %exc = extractvalue {_PAIR} %pair, 0")
                    code.append(f"  %sel = extractvalue {_PAIR} %pair, 1")
                    mapped = "0"
                    for j, sym in enumerate(eff_catches):
                        code += [
                            f"  %id{j} = call i32 @llvm.eh.typeid.for(ptr {sym})",
                            f"  %is{j} = icmp eq i32 %sel, %id{j}",
                            f"  %mapped{j} = select i1 %is{j}, i32 {type_id(sym)}, i32 {mapped}",
                        ]
                        mapped = f"%mapped{j}"
                    code += [
                        f"  call void @_c2lpp_eh_trigger_pad(ptr %frame, ptr %exc, i32 {mapped})",
                        "  unreachable",
                        "}",
                    ]
                    adapters.append("\n".join(code))
                    setup.append(f"  call void @{wrapper}({', '.join(inputs)})")
                    setup.append(f"  call void @_c2lpp_eh_pop(ptr {frame})")
                    setup.append(f"  br label %{normal}")
                    return "\n".join(setup)

            # General case: user functions, constructors/destructors, indirect/virtual calls,
            # variadic calls, and non-void calls execute directly in the translated unit
            # while protected by the active SJLJ frame.
            setup.append(f"  {lhs + ' = ' if lhs else ''}call {call}")
            setup.append(f"  call void @_c2lpp_eh_pop(ptr {frame})")
            setup.append(f"  br label %{normal}")
            return "\n".join(setup)

        body = re.sub(_INVOKE, emit_invoke, body)
        body = _rewrite_phi_preds(body, phi_rewrites)
        body = re.sub(_PAD, lambda m: f"{m[1]}:\n  {m[2]} = load {_PAIR}, ptr {slot}", body)
        body = re.sub(
            r"(?:tail )?call i32 @llvm\.eh\.typeid\.for\(ptr (?:nonnull |noundef )*(@[\w.]+)\)(?: #\d+)?",
            lambda m: f"add i32 0, {type_id(m[1])}",
            body,
        )

        def emit_resume(rm):
            ridx = resume_counter[0]
            resume_counter[0] += 1
            imports.add("declare void @_c2lpp_eh_resume(ptr)")
            return (
                f"  %c2.unwinding.{ridx} = extractvalue {_PAIR} {rm[1]}, 0\n"
                f"  call void @_c2lpp_eh_resume(ptr %c2.unwinding.{ridx})\n"
                f"  unreachable"
            )

        body = re.sub(r"(?m)^  resume \{ ptr, i32 \} (%[\w.]+)$", emit_resume, body)
        body = rewrite_plain_eh_calls(body)

        if re.search(r"(?m)^  .*\b(invoke|landingpad|resume) ", body):
            raise ValueError("unsupported exception control flow")
        return header + body + "}"

    source = re.sub(r"(?ms)^(define [^\n]+\{\n)(.*?)^}", function, source)
    adapter_ir = "\n".join(sorted(declarations) + adapters) if adapters else ""
    return source + "\n" + "\n".join(sorted(imports)) + "\n", adapter_ir
