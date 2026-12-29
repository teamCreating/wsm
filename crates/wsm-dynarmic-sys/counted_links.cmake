# A counted branch normally spills its condition, subtracts the budget,
# reloads the condition, then compares the budget again on each edge.
# For direct successors the subtraction itself can feed JG, after the branch
# has consumed ZF/CF/NZCV. Both paths pay the full block cost exactly once.
wsm_replace(emit_impl [=[    const bool ends_in_check_bit = boost::get<IR::Term::CheckBit>(&block.TerminalRef()) != nullptr && !conf.enable_cycle_counting &&]=]
[=[    const auto& terminal = block.TerminalRef();
    const auto* check = boost::get<IR::Term::CheckBit>(&terminal);
    const auto* branch = boost::get<IR::Term::If>(&terminal);
    const auto direct = [](const IR::Terminal& t) {
        return boost::get<IR::Term::LinkBlock>(&t) != nullptr;
    };
    const bool direct_only = direct(terminal) ||
        (check && direct(check->then_) && direct(check->else_)) ||
        (branch && direct(branch->then_) && direct(branch->else_));
    const size_t link_cycles = conf.enable_cycle_counting && direct_only &&
        !conf.shared_translations && !ctx.IsSingleStep() &&
        conf.HasOptimization(OptimizationFlag::BlockLinking) ? block.CycleCount() : 0;
    const bool ends_in_check_bit = check && (!conf.enable_cycle_counting || link_cycles) &&]=])

wsm_replace(emit_impl [=[    if (conf.enable_cycle_counting) {
        EmitAddCycles(block.CycleCount());]=]
[=[    if (conf.enable_cycle_counting && !link_cycles) {
        EmitAddCycles(block.CycleCount());]=])
wsm_replace(emit_impl [=[    EmitX64::EmitTerminal(block.TerminalRef(), ctx.Location().SetSingleStepping(false), ctx.IsSingleStep());]=]
[=[    counted_link_cycles = link_cycles;
    EmitX64::EmitTerminal(block.TerminalRef(), ctx.Location().SetSingleStepping(false), ctx.IsSingleStep());
    counted_link_cycles = 0;]=])
wsm_replace(emit_impl [=[        code.cmp(qword[rsp + ABI_SHADOW_SPACE + offsetof(StackLayout, cycles_remaining)], 0);]=]
[=[        if (counted_link_cycles) {
            EmitAddCycles(counted_link_cycles);
        } else {
            code.cmp(qword[rsp + ABI_SHADOW_SPACE + offsetof(StackLayout, cycles_remaining)], 0);
        }]=])

# The existing private patch slot holds a PC store plus a dispatcher jump
# even though the same PC store follows it. Leave the six bytes as NOPs
# until the destination exists. Unpatching restores the same fallthrough.
wsm_replace(emit_impl [=[    if (target_code_ptr) {
        code.jg(target_code_ptr);
    } else {
        code.mov(rax, A64::LocationDescriptor{target_desc}.PC());
        code.mov(qword[r15 + JSO(pc)], rax);
        code.jg(code.GetReturnFromRunCodeAddress());
    }
    code.EnsurePatchLocationSize(patch_location, 23);]=]
[=[    if (target_code_ptr) {
        code.jg(target_code_ptr);
    }
    code.EnsurePatchLocationSize(patch_location, WsmBlocks::CountedLinkBytes);]=])

# A private JG can fall through on either a cache miss or an expired quantum.
# The normal dispatcher checks halt and remaining cycles before LookupBlock.
wsm_replace(emit_impl [=[    code.ForceReturnFromRunCode();
}

void A64EmitX64::EmitTerminalImpl(IR::Term::LinkBlockFast]=]
[=[    if (conf.enable_cycle_counting && !conf.shared_translations) {
        code.ReturnFromRunCode();
    } else {
        code.ForceReturnFromRunCode();
    }
}

void A64EmitX64::EmitTerminalImpl(IR::Term::LinkBlockFast]=])
