//! Wire regression tests for owner-keyed native expression variant metadata.
use super::*;

fn text(s:&str)->WireField {
    WireField{data:s.as_ptr(),length:s.len(),value:0,tag:wire_tags::TEXT}
}
fn num(n:u32)->WireField {
    WireField{data:std::ptr::null(),length:0,value:u64::from(n),tag:wire_tags::UNSIGNED}
}
fn absent()->WireField {
    WireField{data:std::ptr::null(),length:0,value:0,tag:wire_tags::ABSENT}
}
fn send(state:&mut Collector,fields:[WireField;9]) {
    unsafe {collect((state as *mut Collector).cast(),107,fields.as_ptr(),fields.len(),0);}
}
fn send_string_image(state:&mut Collector,fields:[WireField;10]) {
    unsafe {collect((state as *mut Collector).cast(),121,fields.as_ptr(),fields.len(),0);}
}
fn statement()->Collector {
    let mut state=Collector::default();
    state.il.expressions.push(Expression{
        function:"f".into(),statement_path:"s".into(),path:"0".into(),
        parent:None,kind:89,operator:None,type_kind:None,reference:None,
        type_size:None,type_alignment:None,constant_kind:None,constant_integer:None,
        related_type_role:None,related_type_kind:None,type_id:None,symbol_id:None,
    });
    state
}
fn statement_fields(variant:u32,payload:WireField)->[WireField;9] {
    [num(0),text("f"),text("s"),absent(),num(0),text("0"),num(89),num(variant),payload]
}

#[test]
fn variant_payloads_preserve_zero_builtin_and_type_operand_identity() {
    let mut state=statement();
    send(&mut state,statement_fields(1,num(0)));
    assert!(!state.malformed);
    assert_eq!(state.il.native_expression_variants[0].payload,
        NativeExpressionPayload::BuiltinOperation(0));
    let mut state=statement();
    state.seen.types.insert(TypeId(42));
    send(&mut state,statement_fields(3,num(42)));
    assert!(!state.malformed);
    assert_eq!(state.il.native_expression_variants[0].payload,
        NativeExpressionPayload::TypeOperand(Some(TypeId(42))));
    let mut state=statement();
    send(&mut state,statement_fields(3,absent()));
    assert!(!state.malformed);
    assert_eq!(state.il.native_expression_variants[0].payload,
        NativeExpressionPayload::TypeOperand(None));
}

#[test]
fn variant_owners_keep_equal_paths_in_separate_trees() {
    let mut state=statement();
    send(&mut state,statement_fields(2,num(1)));
    state.il.control_expressions.push(ControlExpression{
        function:"f".into(),statement_path:"s".into(),role:1,path:"0".into(),
        parent:None,kind:89,operator:None,type_id:None,symbol_id:None,
    });
    send(&mut state,[num(1),text("f"),text("s"),absent(),num(1),text("0"),
        num(89),num(2),num(0)]);
    state.il.initializer_expressions.push(InitializerExpression{
        owner:SymbolId(9),path:"0".into(),parent:None,kind:89,
        operator:None,type_id:None,symbol_id:None,
    });
    send(&mut state,[num(2),absent(),absent(),num(9),num(0),text("0"),
        num(89),num(4),absent()]);
    state.il.constructor_initializer_expressions.push(ConstructorInitializerExpression{
        routine:SymbolId(9),position:0,path:"0".into(),parent:None,kind:89,
        operator:None,type_id:None,symbol_id:None,
    });
    send(&mut state,[num(3),absent(),absent(),num(9),num(0),text("0"),
        num(89),num(4),absent()]);
    assert!(!state.malformed);
    assert_eq!(state.il.native_expression_variants.len(),4);
    assert_eq!(state.il.native_expression_variants[1].payload,
        NativeExpressionPayload::BuiltinChooseFirst(false));
}

#[test]
fn malformed_or_duplicate_variant_metadata_rejects() {
    for fields in [
        statement_fields(2,num(2)),
        statement_fields(3,num(99)),
        statement_fields(1,absent()),
        statement_fields(6,num(0)),
        statement_fields(5,num(128 << 8)),
        statement_fields(5,absent()),
    ] {
        let mut state=statement();
        send(&mut state,fields);
        assert!(state.malformed && !state.panicked);
    }
    let mut state=statement();
    let mut wrong=statement_fields(1,num(0));
    wrong[6]=num(88);
    send(&mut state,wrong);
    assert!(state.malformed);
    let mut state=statement();
    send(&mut state,statement_fields(1,num(0)));
    send(&mut state,statement_fields(1,num(0)));
    assert!(state.malformed);
    let mut state=Collector::default();
    send(&mut state,statement_fields(1,num(0)));
    assert!(state.malformed);
}

#[test]
fn dynamic_initializer_kind_and_presence_are_not_object_lifetime_proof() {
    let mut state=statement();
    send(&mut state,statement_fields(5,num(3 | (19 << 8))));
    assert!(!state.malformed);
    assert_eq!(state.il.native_expression_variants[0].payload,
        NativeExpressionPayload::DynamicInitializer {kind:3,flags:19});
}

fn native_variant_kind(family:u32)->u32 {
    (0..4096).find(|&kind|graph::native_expression_variant_family(kind)==family)
        .expect("configured native variant kind")
}

#[test]
fn independent_metadata_coverage_rejects_missing_wrong_and_extra_records() {
    let mut state=statement();
    let kind=native_variant_kind(1);
    state.il.expressions[0].kind=kind;
    let mut fields=statement_fields(1,num(0));
    fields[6]=num(kind);
    send(&mut state,fields);
    assert!(!state.malformed);
    state.il.control_expressions.push(ControlExpression{
        function:"f".into(),statement_path:"s".into(),role:1,path:"0".into(),
        parent:None,kind,operator:None,type_id:None,symbol_id:None,
    });
    state.il.initializer_expressions.push(InitializerExpression{
        owner:SymbolId(9),path:"0".into(),parent:None,kind,
        operator:None,type_id:None,symbol_id:None,
    });
    state.il.constructor_initializer_expressions.push(ConstructorInitializerExpression{
        routine:SymbolId(9),position:0,path:"0".into(),parent:None,kind,
        operator:None,type_id:None,symbol_id:None,
    });
    assert!(validate_native_expression_variant_coverage(&state.il).is_err());
    send(&mut state,[num(1),text("f"),text("s"),absent(),num(1),text("0"),num(kind),num(1),num(0)]);
    send(&mut state,[num(2),absent(),absent(),num(9),num(0),text("0"),num(kind),num(1),num(0)]);
    send(&mut state,[num(3),absent(),absent(),num(9),num(0),text("0"),num(kind),num(1),num(0)]);
    assert!(!state.malformed);
    validate_native_expression_variant_coverage(&state.il).unwrap();
    for index in 0..4 {
        let mut missing=state.il.clone();
        missing.native_expression_variants.remove(index);
        assert!(validate_native_expression_variant_coverage(&missing).is_err());
    }
    let mut wrong=state.il.clone();
    wrong.native_expression_variants[0].payload=NativeExpressionPayload::TypeOperand(None);
    assert!(validate_native_expression_variant_coverage(&wrong).is_err());
    let mut extra=state.il.clone();
    extra.native_expression_variants.push(extra.native_expression_variants[0].clone());
    assert!(validate_native_expression_variant_coverage(&extra).is_err());
}

#[test]
fn generic_selected_operand_requires_original_direct_value_child() {
    let mut state=statement();
    let kind=native_variant_kind(6);
    state.il.expressions[0].kind=kind;
    let mut fields=statement_fields(6,num(2));
    fields[6]=num(kind);
    send(&mut state,fields);
    assert!(!state.malformed);
    assert!(validate_native_expression_variant_coverage(&state.il).is_err());
    let mut child=state.il.expressions[0].clone();
    child.path="0.2".into();
    child.parent=Some("0".into());
    child.kind=(0..4096).find(|&k|graph::native_expression_kind(k)==1).unwrap();
    let child_kind=child.kind;
    state.il.expressions.push(child);
    send(&mut state,[num(0),text("f"),text("s"),absent(),num(0),text("0.2"),num(child_kind),num(7),num(42)]);
    assert!(!state.malformed);
    validate_native_expression_variant_coverage(&state.il).unwrap();
    let mut detached=state.il.clone();
    detached.expressions[1].parent=None;
    assert!(validate_native_expression_variant_coverage(&detached).is_err());
    let mut type_operand=state.il.clone();
    type_operand.expressions[1].kind=native_variant_kind(3);
    assert!(validate_native_expression_variant_coverage(&type_operand).is_err());
    let mut wrong_ordinal=state.il.clone();
    wrong_ordinal.native_expression_variants[0].payload=NativeExpressionPayload::GenericSelectedOperand(0);
    assert!(validate_native_expression_variant_coverage(&wrong_ordinal).is_err());
}


#[test]
fn constructor_provenance_distinguishes_source_fallback_and_executable_roots() {
    let mut state=Collector::default();
    state.il.constructor_initializers.push(ConstructorInitializer {
        routine:SymbolId(9),position:0,kind:3,target_type:None,target_field:None,
        compiler_generated:false,braced:false,use_field_initializer:false,
        pack_expansion:false,
    });
    state.il.native_constructor_root_admissions.push(NativeConstructorRootAdmission {
        routine:SymbolId(9),position:0,present:true,
    });
    let fields=[num(9),num(0),num(4),num(2),num(1),num(0),num(2)];
    assert!(validate_constructor_init_provenance(&state.il).is_err());
    unsafe {collect((&mut state as *mut Collector).cast(),108,fields.as_ptr(),fields.len(),0);}
    assert!(!state.malformed);
    validate_constructor_init_provenance(&state.il).unwrap();
    let p=&state.il.native_constructor_init_provenance[0];
    assert_eq!(p.executable_root_count,2);
    assert_eq!(p.selected_root,2);
    assert!(!p.source_is_executable_root);
    for (index,value) in [(3,num(0)),(4,num(0)),(5,num(2)),(6,num(1))] {
        let mut bad=fields;
        bad[index]=value;
        if index==3 {bad[5]=num(1);}
        let mut other=Collector::default();
        unsafe {collect((&mut other as *mut Collector).cast(),108,bad.as_ptr(),bad.len(),0);}
        assert!(other.malformed);
    }
    let mut wrong=state.il.clone();
    wrong.native_constructor_init_provenance[0].position=1;
    assert!(validate_constructor_init_provenance(&wrong).is_err());
    let mut missing=state.il.clone();
    missing.native_constructor_init_provenance.clear();
    assert!(validate_constructor_init_provenance(&missing).is_err());
    let mut duplicate=state.il.clone();
    duplicate.native_constructor_init_provenance.push(p.clone());
    assert!(validate_constructor_init_provenance(&duplicate).is_err());
}


#[test]
fn constructor_constant_tree_preserves_repeat_and_rejects_missing_children() {
    let mut state=Collector::default();
    state.il.constructor_initializers.push(ConstructorInitializer {
        routine:SymbolId(9),position:0,kind:3,target_type:None,target_field:None,
        compiler_generated:false,braced:true,use_field_initializer:false,
        pack_expansion:false,
    });
    let root=[num(9),num(0),num(1),num(0),absent(),absent()];
    unsafe {collect((&mut state as *mut Collector).cast(),109,root.as_ptr(),root.len(),0);}
    state.seen.types.insert(TypeId(42));
    let records=[
        [num(9),num(0),text("0"),absent(),num(1),num(42),num(1),num(2),absent(),num(1),num(0),absent(),absent()],
        [num(9),num(0),text("0.0"),text("0"),num(2),absent(),num(3),num(0),num(3),num(0),num(0),absent(),absent()],
        [num(9),num(0),text("0.1"),text("0"),num(3),absent(),num(2),num(1),num(5),num(0),num(0),absent(),absent()],
        [num(9),num(0),text("0.1.0"),text("0.1"),num(4),num(42),num(4),num(0),num(17),num(0),num(0),absent(),absent()],
    ];
    for fields in records {
        unsafe {collect((&mut state as *mut Collector).cast(),110,fields.as_ptr(),fields.len(),0);}
    }
    assert!(!state.malformed);
    validate_ctor_constant_trees(&state.il).unwrap();
    for index in 0..4 {
        let mut missing=state.il.clone();
        missing.native_ctor_constant_nodes.remove(index);
        assert!(validate_ctor_constant_trees(&missing).is_err());
    }
    let mut wrong=state.il.clone();
    wrong.native_ctor_constant_nodes[2].child_count=0;
    assert!(validate_ctor_constant_trees(&wrong).is_err());
    let mut wrong=state.il.clone();
    wrong.native_ctor_constant_nodes[3].parent=Some("0".into());
    assert!(validate_ctor_constant_trees(&wrong).is_err());
    let mut wrong=state.il.clone();
    wrong.native_ctor_constant_roots.clear();
    assert!(validate_ctor_constant_trees(&wrong).is_err());
    let mut wrong=state.il.clone();
    wrong.native_ctor_constant_nodes.push(wrong.native_ctor_constant_nodes[0].clone());
    assert!(validate_ctor_constant_trees(&wrong).is_err());
}


#[test]
fn dynamic_init_identity_joins_ordered_destructions_without_name_matching() {
    let mut il=Il::default();
    let routine=SymbolId(9);
    il.routine_identities.push(RoutineIdentity{routine,function:"f".into()});
    il.object_lifetimes.extend([
        ObjectLifetime{routine,id:0,parent:None,kind:0},
        ObjectLifetime{routine,id:1,parent:Some(0),kind:1},
    ]);
    for position in 0..2 {
        il.native_constructor_init_provenance.push(NativeConstructorInitProvenance {
            routine,position,dynamic_kind:Some(4),executable_root_count:0,
            source_root_present:false,source_is_executable_root:false,selected_root:0,
        });
        il.lifetime_destructions.push(LifetimeDestruction{
            routine,lifetime:0,position,variable:None,destructor:Some(SymbolId(55)),
        });
        il.native_dynamic_init_identities.push(NativeDynamicInitIdentity {
            routine,context:0,position,path:None,destruction_region:None,
            id:position+1,kind:4,flags:7,lifetime:Some(0),expression_lifetime:Some(1),
            has_variable:false,
        });
        il.native_dynamic_init_identities.push(NativeDynamicInitIdentity {
            routine,context:2,position,path:None,destruction_region:Some(0),
            id:2-position,kind:4,flags:7,lifetime:Some(0),expression_lifetime:None,
            has_variable:false,
        });
    }
    validate_dynamic_init_identities(&il).unwrap();
    for i in 0..il.native_dynamic_init_identities.len() {
        let mut missing=il.clone();
        missing.native_dynamic_init_identities.remove(i);
        assert!(validate_dynamic_init_identities(&missing).is_err());
    }
    let mut wrong=il.clone();
    wrong.native_dynamic_init_identities[1].id=1;
    assert!(validate_dynamic_init_identities(&wrong).is_err());
    let mut wrong=il.clone();
    wrong.native_dynamic_init_identities[1].expression_lifetime=Some(0);
    assert!(validate_dynamic_init_identities(&wrong).is_err());
    let mut wrong=il.clone();
    wrong.native_dynamic_init_identities[1].destruction_region=Some(1);
    assert!(validate_dynamic_init_identities(&wrong).is_err());
}


#[test]
fn constant_tree_owners_cannot_alias_equal_paths_across_contexts() {
    let mut il=Il::default();
    let routine=SymbolId(9);
    il.routine_identities.push(RoutineIdentity{routine,function:"f".into()});
    il.statement_initializations.push(StatementInitialization {
        function:"f".into(),statement_path:"0".into(),symbol:None,kind:1,
        follows_execution:false,braced:true,role:0,
    });
    il.dynamic_initializers.push(DynamicInitializer {
        symbol:routine,kind:1,expression_kind:None,operator:None,
    });
    il.native_expression_variants.push(NativeExpressionVariant {
        owner:NativeExpressionOwner::Statement{function:"f".into(),statement_path:"0".into()},
        path:"0".into(),expression_kind:1,
        payload:NativeExpressionPayload::DynamicInitializer{kind:1,flags:0},
    });
    for (context,statement,expression) in [(1,Some("0"),None),(2,None,None),
        (3,Some("0"),Some("0"))] {
        il.native_ctor_constant_roots.push(NativeCtorConstantRoot{
            routine,position:0,present:true,context,
            owner_statement:statement.map(str::to_owned),
            owner_expression:expression.map(str::to_owned),
        });
        il.native_ctor_constant_nodes.push(NativeCtorConstantNode{
            routine,position:0,path:"0".into(),parent:None,kind:1,
            ty:Some(TypeId(4)),family:4,child_count:0,
            payload:Some(NativeCtorConstantPayload::Unsigned(42)),flags:0,context,
            owner_statement:statement.map(str::to_owned),
            owner_expression:expression.map(str::to_owned),
        });
    }
    validate_ctor_constant_trees(&il).unwrap();
    for i in 0..3 {
        let mut missing=il.clone();
        missing.native_ctor_constant_roots.remove(i);
        assert!(validate_ctor_constant_trees(&missing).is_err());
        let mut missing=il.clone();
        missing.native_ctor_constant_nodes.remove(i);
        assert!(validate_ctor_constant_trees(&missing).is_err());
    }
    let mut wrong=il.clone();
    wrong.native_ctor_constant_nodes[2].context=1;
    wrong.native_ctor_constant_nodes[2].owner_expression=None;
    assert!(validate_ctor_constant_trees(&wrong).is_err());
}


#[test]
fn executable_initializer_forest_retains_ordered_constructor_arguments_and_nested_roots() {
    let mut il=Il::default();
    let routine=SymbolId(9);
    il.native_constructor_init_provenance.push(NativeConstructorInitProvenance {
        routine,position:0,dynamic_kind:Some(4),executable_root_count:2,
        source_root_present:true,source_is_executable_root:false,selected_root:2,
    });
    il.native_ctor_constant_roots.push(NativeCtorConstantRoot {
        routine,position:0,present:true,context:0,owner_statement:None,owner_expression:None,
    });
    il.native_ctor_constant_nodes.push(NativeCtorConstantNode {
        routine,position:0,path:"0".into(),parent:None,kind:1,ty:None,
        family:5,child_count:0,payload:Some(NativeCtorConstantPayload::Unsigned(4)),
        flags:1,context:0,owner_statement:None,owner_expression:None,
    });
    let owner=NativeInitializerExecOwner {
        symbol:routine,position:0,context:0,statement:None,expression:None,nested:None,
    };
    let nested=NativeInitializerExecOwner{nested:Some("0".into()),..owner.clone()};
    il.native_initializer_exec_roots.extend([
        NativeInitializerExecRoots{owner:owner.clone(),count:2,constructor:Some(SymbolId(77))},
        NativeInitializerExecRoots{owner:nested.clone(),count:1,constructor:None},
    ]);
    let kind=(0..4096).find(|&k|graph::native_expression_kind(k)!=4).unwrap();
    for (owner,path,parent,count) in [
        (owner.clone(),"0",None,1),(owner.clone(),"0.0",Some("0"),0),
        (owner,"1",None,0),(nested,"0",None,0),
    ] {
        il.native_initializer_exec_nodes.push(NativeInitializerExecNode {
            owner,path:path.into(),parent:parent.map(str::to_owned),kind,
            operator:None,ty:None,symbol:None,child_count:count,
            integer:None,embedded_statement:false,
        });
    }
    validate_initializer_exec_trees(&il).unwrap();
    for i in 0..il.native_initializer_exec_nodes.len() {
        let mut wrong=il.clone();
        wrong.native_initializer_exec_nodes.remove(i);
        assert!(validate_initializer_exec_trees(&wrong).is_err());
    }
    let mut wrong=il.clone();
    wrong.native_initializer_exec_roots[0].count=1;
    assert!(validate_initializer_exec_trees(&wrong).is_err());
    let mut wrong=il.clone();
    wrong.native_initializer_exec_roots[1].owner.nested=Some("1".into());
    assert!(validate_initializer_exec_trees(&wrong).is_err());
    let mut wrong=il.clone();
    wrong.native_initializer_exec_nodes[1].parent=Some("1".into());
    assert!(validate_initializer_exec_trees(&wrong).is_err());
}


#[test]
fn supplemental_statement_graph_requires_original_owner_and_complete_branch_lists() {
    let mut il=Il::default();
    let routine=SymbolId(9);
    il.routine_identities.push(RoutineIdentity{routine,function:"f".into()});
    let stmt_kind=|n| (0..4096).find(|&k|graph::native_statement_kind(k)==n).unwrap();
    let expr_kind=|n| (0..4096).find(|&k|graph::native_expression_kind(k)==n).unwrap();
    il.control_expressions.push(ControlExpression {
        function:"f".into(),statement_path:"0".into(),role:1,path:"0".into(),
        parent:None,kind:expr_kind(4),operator:None,type_id:None,symbol_id:None,
    });
    let owner=NativeSupplementalBlockOwner {
        initializer:NativeInitializerExecOwner{symbol:routine,position:1,context:4,
            statement:Some("0".into()),expression:Some("0".into()),nested:None},
        from_exec:false,expression_path:"0".into(),
    };
    for (path,parent,edge,category,kind,count) in [
        ("0",None,"embedded",0,0,1),
        ("0.0",Some("0"),"item",1,stmt_kind(2),3),
        ("0.0.0",Some("0.0"),"primary",0,0,0),
        ("0.0.1",Some("0.0"),"declarations",0,0,0),
        ("0.0.2",Some("0.0"),"block",0,0,2),
        ("0.0.2.0",Some("0.0.2"),"item",1,stmt_kind(3),4),
        ("0.0.2.0.0",Some("0.0.2.0"),"primary",0,0,1),
        ("0.0.2.0.0.0",Some("0.0.2.0.0"),"item",2,expr_kind(1),1),
        ("0.0.2.0.0.0.0",Some("0.0.2.0.0.0"),"operands",0,0,0),
        ("0.0.2.0.1",Some("0.0.2.0"),"declarations",0,0,0),
        ("0.0.2.0.2",Some("0.0.2.0"),"then",0,0,0),
        ("0.0.2.0.3",Some("0.0.2.0"),"else",0,0,0),
        ("0.0.2.1",Some("0.0.2"),"item",1,stmt_kind(12),2),
        ("0.0.2.1.0",Some("0.0.2.1"),"primary",0,0,0),
        ("0.0.2.1.1",Some("0.0.2.1"),"declarations",0,0,0),
    ] {
        il.native_supplemental_block_nodes.push(NativeSupplementalBlockNode {
            owner:owner.clone(),path:path.into(),parent:parent.map(str::to_owned),
            edge:edge.into(),category,kind,count,ty:None,symbol:None,operator:None,
            integer:None,flags:0,
        });
    }
    validate_supplemental_block_graph(&il).unwrap();
    for i in 0..il.native_supplemental_block_nodes.len() {
        let mut wrong=il.clone();
        wrong.native_supplemental_block_nodes.remove(i);
        assert!(validate_supplemental_block_graph(&wrong).is_err(),"missing node {i}");
    }
    let mut wrong=il.clone();
    wrong.native_supplemental_block_nodes[11].edge="body".into();
    assert!(validate_supplemental_block_graph(&wrong).is_err());
    let mut wrong=il.clone();
    wrong.native_supplemental_block_nodes[0].owner.initializer.position=4;
    assert!(validate_supplemental_block_graph(&wrong).is_err());
    let mut wrong=il.clone();
    wrong.control_expressions.clear();
    assert!(validate_supplemental_block_graph(&wrong).is_err());
    #[cfg(feature="codegen")]
    {
        assert!(codegen::lower_edg(&il).is_err());
        assert!(codegen::emit_edg_object(&il).is_err());
    }
}


#[test]
fn file_initializer_identity_preserves_shared_schedule_entry_and_distinct_full_expression_region() {
    let mut il=Il::default();
    let variable=SymbolId(9);
    il.symbols.extend([
        Symbol{id:variable,kind:2,name:"global".into()},
        Symbol{id:SymbolId(10),kind:1,name:"destroy_global".into()},
    ]);
    il.dynamic_initializers.push(DynamicInitializer {
        symbol:variable,kind:4,expression_kind:None,operator:None,
    });
    il.scope_dynamic_initializers.push(ScopeDynamicInitializer {
        scope:"1:".into(),position:0,variable:Some(variable),
        destructor:Some(SymbolId(10)),kind:4,
    });
    let declaration=NativeFileInitIdentity {
        context:0,owner:Some(variable),scope:None,position:0,path:None,
        id:1,kind:4,variable:Some(variable),destructor:Some(SymbolId(10)),
        lifetime:Some(1),expression_lifetime:Some(2),
    };
    let schedule=NativeFileInitIdentity {
        context:1,owner:None,scope:Some("1:".into()),..declaration.clone()
    };
    il.native_file_init_identities.extend([declaration,schedule]);
    validate_file_init_identities(&il).unwrap();
    let mut wrong=il.clone();
    wrong.native_file_init_identities[1].expression_lifetime=Some(1);
    assert!(validate_file_init_identities(&wrong).is_err());
    let mut wrong=il.clone();
    wrong.native_file_init_identities[1].position=1;
    assert!(validate_file_init_identities(&wrong).is_err());
    let mut wrong=il.clone();
    wrong.native_file_init_identities.pop();
    assert!(validate_file_init_identities(&wrong).is_err());
    let mut wrong=il.clone();
    wrong.native_file_init_identities.push(wrong.native_file_init_identities[0].clone());
    assert!(validate_file_init_identities(&wrong).is_err());
}

#[test]
fn file_scope_identity_census_never_infers_ownership_from_variable_names_or_order() {
    let mut il=Il::default();
    // Large generated TUs must construct the census in linear expected time.
    // Keep every initializer's original identity distinct even when every
    // name, kind and lifetime fact happens to look the same.
    for n in 0..2048_u32 {
        let variable=SymbolId(1000+n);
        let destructor=SymbolId(6000+n);
        il.symbols.push(Symbol{id:variable,kind:2,name:"global".into()});
        il.symbols.push(Symbol{id:destructor,kind:1,name:"dtor".into()});
        il.dynamic_initializers.push(DynamicInitializer {
            symbol:variable,kind:4,expression_kind:None,operator:None,
        });
        let declaration=NativeFileInitIdentity {
            context:0,owner:Some(variable),scope:None,position:0,path:None,
            id:n+1,kind:4,variable:Some(variable),destructor:Some(destructor),
            lifetime:Some(n+1),expression_lifetime:Some(5000+n),
        };
        il.native_file_init_identities.push(declaration.clone());
        if n%2==0 {
            il.scope_dynamic_initializers.push(ScopeDynamicInitializer {
                scope:"1:nested".into(),position:n/2,
                variable:Some(variable),destructor:Some(destructor),kind:4,
            });
            il.native_file_init_identities.push(NativeFileInitIdentity {
                context:1,owner:None,scope:Some("1:nested".into()),position:n/2,
                ..declaration
            });
        }
    }
    let joins=collect_file_init_identity_associations(&il).unwrap();
    assert_eq!(joins.len(),2048);
    assert_eq!(joins.iter().filter(|a|a.scope.is_some()).count(),1024);
    assert_eq!(joins[0].declaration,Some(SymbolId(1000)));
    assert_eq!(joins[0].scope,Some(FileInitScopePosition {
        scope:"1:nested".into(),position:0,
    }));
    assert_eq!(joins[1].declaration,Some(SymbolId(1001)));
    assert!(joins[1].scope.is_none(), "a missing post-lowering scope edge is UNKNOWN");

    // Preserve identical variable/destructor evidence, but substitute a
    // different opaque pointer ID on one surviving schedule occurrence.
    // The two sides remain independently valid and no join may be invented.
    let mut changed=il.clone();
    let scope_entry=changed.native_file_init_identities.iter_mut()
        .find(|d|d.context==1).unwrap();
    scope_entry.id=50000;
    let separated=collect_file_init_identity_associations(&changed).unwrap();
    assert_eq!(separated.len(),2049);
    assert_eq!(separated.iter().filter(|a|a.scope.is_some() &&
                    a.declaration.is_none()).count(),1);
    assert_eq!(separated.iter().filter(|a|a.declaration.is_some() &&
                    a.scope.is_none()).count(),1025);
}

#[test]
fn file_region_join_rejects_ambiguous_public_il_without_collapsing_duplicates() {
    let mut il=Il::default();
    il.symbols.extend([
        Symbol{id:SymbolId(4),kind:2,name:"a".into()},
        Symbol{id:SymbolId(5),kind:2,name:"b".into()},
        Symbol{id:SymbolId(6),kind:1,name:"destroy".into()},
    ]);
    for id in [4,5] {
        il.dynamic_initializers.push(DynamicInitializer {
            symbol:SymbolId(id),kind:4,expression_kind:None,operator:None,
        });
        il.native_file_init_identities.push(NativeFileInitIdentity {
            context:0,owner:Some(SymbolId(id)),scope:None,position:0,path:None,
            id,kind:4,variable:None,destructor:Some(SymbolId(6)),
            lifetime:None,expression_lifetime:None,
        });
    }
    assert_eq!(collect_file_init_identity_associations(&il).unwrap().len(),2);
    let mut wrong=il.clone();
    wrong.dynamic_initializers.push(wrong.dynamic_initializers[0].clone());
    assert!(collect_file_init_identity_associations(&wrong).is_err(),
        "duplicate declaration records must not be silently overwritten");

    let mut wrong=il.clone();
    wrong.native_file_init_identities[1].id=4;
    assert!(collect_file_init_identity_associations(&wrong).is_err(),
        "one original native initializer pointer cannot own two declarations");

    let mut wrong=il.clone();
    wrong.symbols[2].kind=2;
    assert!(collect_file_init_identity_associations(&wrong).is_err(),
        "a destructor witness cannot name a variable symbol");

    let mut wrong=il.clone();
    wrong.native_file_init_identities[0].variable=Some(SymbolId(6));
    assert!(collect_file_init_identity_associations(&wrong).is_err(),
        "a source object witness cannot name a routine symbol");

    let mut wrong=il;
    wrong.scope_dynamic_initializers.push(ScopeDynamicInitializer {
        scope:"1:".into(),position:0,variable:None,
        destructor:Some(SymbolId(6)),kind:4,
    });
    wrong.native_file_init_identities.push(NativeFileInitIdentity {
        context:1,owner:None,scope:Some("1:".into()),position:0,path:None,
        id:10,kind:4,variable:None,destructor:Some(SymbolId(6)),
        lifetime:None,expression_lifetime:None,
    });
    assert_eq!(collect_file_init_identity_associations(&wrong).unwrap().len(),3);
    wrong.scope_dynamic_initializers.push(wrong.scope_dynamic_initializers[0].clone());
    assert!(collect_file_init_identity_associations(&wrong).is_err(),
        "repeated scope ordinals must not be swallowed by HashMap collection");
}

#[test]
fn thousands_of_constructor_exec_roots_have_linear_exact_owner_provenance() {
    let mut il=Il::default();
    // A translation unit with many explicit constructor initializers, all
    // lacking executable root expressions. Native count zero is a witness,
    // not permission to infer that initialization has no effects.
    for position in 0..4096_u32 {
        let routine=SymbolId(100+position);
        il.constructor_initializers.push(ConstructorInitializer {
            routine,position:0,kind:1,target_type:None,target_field:None,
            compiler_generated:false,braced:false,
            use_field_initializer:false,pack_expansion:false,
        });
        il.native_constructor_root_admissions.push(NativeConstructorRootAdmission {
            routine,position:0,present:false,
        });
        il.native_constructor_init_provenance.push(NativeConstructorInitProvenance {
            routine,position:0,dynamic_kind:None,executable_root_count:0,
            source_root_present:false,source_is_executable_root:false,selected_root:0,
        });
        il.native_ctor_constant_roots.push(NativeCtorConstantRoot {
            routine,position:0,present:false,context:0,
            owner_statement:None,owner_expression:None,
        });
        il.native_initializer_exec_roots.push(NativeInitializerExecRoots {
            owner:NativeInitializerExecOwner {
                symbol:routine,position:0,context:0,statement:None,
                expression:None,nested:None,
            },
            count:0,constructor:None,
        });
    }
    validate_constructor_init_provenance(&il).unwrap();
    validate_ctor_constant_trees(&il).unwrap();
    validate_initializer_exec_trees(&il).unwrap();
    let mut wrong=il.clone();
    wrong.native_constructor_init_provenance.push(
        wrong.native_constructor_init_provenance[0].clone());
    assert!(validate_initializer_exec_trees(&wrong).is_err(),
        "duplicate source proofs cannot make an executable-root witness ambiguous");
    let mut wrong=il.clone();
    wrong.native_initializer_exec_roots.pop();
    assert!(validate_initializer_exec_trees(&wrong).is_err(),
        "a missing zero-count root witness remains an error");
    let mut wrong=il.clone();
    wrong.native_constructor_init_provenance[1].executable_root_count=1;
    assert!(validate_initializer_exec_trees(&wrong).is_err(),
        "native executable roots must exactly match independent count");
    let mut wrong=il.clone();
    wrong.native_constructor_init_provenance.push(NativeConstructorInitProvenance {
        routine:SymbolId(99999),position:0,dynamic_kind:None,
        executable_root_count:0,source_root_present:false,
        source_is_executable_root:false,selected_root:0,
    });
    assert!(validate_initializer_exec_trees(&wrong).is_err(),
        "a source proof without a matching native root is not silently ignored");

    // This lower-level validator must also reject duplicate declaration
    // owners rather than silently replacing one in HashMap::collect().
    let mut wrong=il.clone();
    wrong.constructor_initializers.push(wrong.constructor_initializers[0].clone());
    assert!(validate_constructor_init_provenance(&wrong).is_err());
}

#[test]
fn constructor_exec_witness_checks_duplicate_keys_even_when_first_proof_matches() {
    let mut il=Il::default();
    let routine=SymbolId(55);
    il.native_constructor_init_provenance.push(NativeConstructorInitProvenance {
        routine,position:0,dynamic_kind:Some(4),executable_root_count:0,
        source_root_present:false,source_is_executable_root:false,selected_root:0,
    });
    il.native_ctor_constant_roots.push(NativeCtorConstantRoot {
        routine,position:0,present:false,context:0,
        owner_statement:None,owner_expression:None,
    });
    il.native_initializer_exec_roots.push(NativeInitializerExecRoots {
        owner:NativeInitializerExecOwner {
            symbol:routine,position:0,context:0,statement:None,
            expression:None,nested:None,
        },
        count:0,constructor:None,
    });
    validate_initializer_exec_trees(&il).unwrap();
    let mut duplicate=il.clone();
    duplicate.native_constructor_init_provenance.push(
        NativeConstructorInitProvenance {
            executable_root_count:1,source_root_present:true,
            selected_root:2,
            ..duplicate.native_constructor_init_provenance[0].clone()
        }
    );
    assert!(validate_initializer_exec_trees(&duplicate).is_err());
}

#[test]
fn integer_payloads_keep_full_width_and_owner_identity() {
    let mut state=statement();
    let kind=native_variant_kind(7);
    state.il.expressions[0].kind=kind;
    let mut wide=num(0);
    wide.value=u64::MAX;
    let mut fields=statement_fields(8,wide);
    fields[6]=num(kind);
    send(&mut state,fields);
    state.il.control_expressions.push(ControlExpression{
        function:"f".into(),statement_path:"s".into(),role:1,path:"0".into(),
        parent:None,kind,operator:None,type_id:None,symbol_id:None,
    });
    send(&mut state,[num(1),text("f"),text("s"),absent(),num(1),text("0"),num(kind),num(7),wide]);
    state.il.initializer_expressions.push(InitializerExpression{
        owner:SymbolId(9),path:"0".into(),parent:None,kind,
        operator:None,type_id:None,symbol_id:None,
    });
    send(&mut state,[num(2),absent(),absent(),num(9),num(0),text("0"),num(kind),num(7),num(0)]);
    state.il.constructor_initializer_expressions.push(ConstructorInitializerExpression{
        routine:SymbolId(9),position:0,path:"0".into(),parent:None,kind,
        operator:None,type_id:None,symbol_id:None,
    });
    send(&mut state,[num(3),absent(),absent(),num(9),num(0),text("0"),num(kind),num(7),absent()]);
    assert!(!state.malformed);
    let expected=[
        NativeExpressionPayload::ConstantInteger{bits:Some(u64::MAX),signed:true},
        NativeExpressionPayload::ConstantInteger{bits:Some(u64::MAX),signed:false},
        NativeExpressionPayload::ConstantInteger{bits:Some(0),signed:false},
        NativeExpressionPayload::ConstantInteger{bits:None,signed:false},
    ];
    for (record,payload) in state.il.native_expression_variants.iter().zip(expected) {
        assert_eq!(record.payload,payload);
    }
    validate_native_expression_variant_coverage(&state.il).unwrap();
    for index in 0..4 {
        let mut missing=state.il.clone();
        missing.native_expression_variants.remove(index);
        assert!(validate_native_expression_variant_coverage(&missing).is_err());
    }
    let mut malformed=statement();
    malformed.il.expressions[0].kind=kind;
    fields[8]=absent();
    send(&mut malformed,fields);
    assert!(malformed.malformed);
}

#[test]
fn float_payload_preserves_exact_ieee_images() {
    for (variant,width,bits) in [(9,32,0x80000000u64),(9,32,0x7fc01234),
        (10,64,0x8000000000000000),(10,64,0x7ff8000000001234)] {
        let mut state=statement();
        let kind=native_variant_kind(7);
        state.il.expressions[0].kind=kind;
        let mut raw=num(0);
        raw.value=bits;
        let mut fields=statement_fields(variant,raw);
        fields[6]=num(kind);
        send(&mut state,fields);
        assert!(!state.malformed);
        assert_eq!(state.il.native_expression_variants[0].payload,
            NativeExpressionPayload::ConstantFloat{width,bits});
        validate_native_expression_variant_coverage(&state.il).unwrap();
        state.il.control_expressions.push(ControlExpression{
            function:"f".into(),statement_path:"s".into(),role:1,path:"0".into(),
            parent:None,kind,operator:None,type_id:None,symbol_id:None,
        });
        send(&mut state,[num(1),text("f"),text("s"),absent(),num(1),text("0"),num(kind),num(variant),raw]);
        assert!(!state.malformed);
        validate_native_expression_variant_coverage(&state.il).unwrap();
    }
    for (variant,raw) in [(9,absent()),(10,absent()),(9,WireField{value:u64::MAX,..num(0)})] {
        let mut state=statement();
        send(&mut state,statement_fields(variant,raw));
        assert!(state.malformed);
    }
}

#[test]
fn string_images_preserve_embedded_nuls_and_all_expression_owners() {
    let mut state=statement();
    state.seen.types.insert(TypeId(42));
    state.il.types.push(TypeDef{id:TypeId(42),kind:0,related_role:None,related:None});
    state.il.control_expressions.push(ControlExpression{
        function:"f".into(),statement_path:"s".into(),role:1,path:"0".into(),
        parent:None,kind:89,operator:None,type_id:Some(TypeId(42)),symbol_id:None,
    });
    state.il.initializer_expressions.push(InitializerExpression{
        owner:SymbolId(9),path:"0".into(),parent:None,kind:89,
        operator:None,type_id:Some(TypeId(42)),symbol_id:None,
    });
    state.il.constructor_initializer_expressions.push(ConstructorInitializerExpression{
        routine:SymbolId(9),position:2,path:"0".into(),parent:None,kind:89,
        operator:None,type_id:Some(TypeId(42)),symbol_id:None,
    });
    let hex=text("61006200");
    for (context,owner,position) in [(0,absent(),0),(1,absent(),1),(2,num(9),0),(3,num(9),2)] {
        let fields=[num(context),if context<2 {text("f")} else {absent()},
            if context<2 {text("s")} else {absent()},owner,num(position),
            text("0"),num(42),hex,num(89),num(17)];
        send_string_image(&mut state,fields);
        assert!(!state.malformed);
    }
    assert_eq!(state.il.native_expression_string_images.len(),4);
    assert!(state.il.native_expression_string_images.iter().all(|image|
        image.bytes==[b'a',0,b'b',0] && image.identity==Some(17)));
    validate_native_expression_variant_coverage(&state.il).unwrap();
}

#[test]
fn string_image_decoder_rejects_bad_owner_type_nul_and_duplicates() {
    let mut state=statement();
    state.seen.types.insert(TypeId(42));
    state.il.types.push(TypeDef{id:TypeId(42),kind:0,related_role:None,related:None});
    let fields=[num(0),text("f"),text("s"),absent(),num(0),text("0"),
        num(42),text("61006200"),num(89),num(17)];
    send_string_image(&mut state,fields);
    assert!(!state.malformed);
    send_string_image(&mut state,fields);
    assert!(state.malformed);

    let mut state=statement();
    state.seen.types.insert(TypeId(42));
    state.il.types.push(TypeDef{id:TypeId(42),kind:0,related_role:None,related:None});
    let mut bad=fields;
    bad[7]=text("610062");
    send_string_image(&mut state,bad);
    assert!(state.malformed);

    let mut state=statement();
    state.seen.types.insert(TypeId(42));
    state.il.types.push(TypeDef{id:TypeId(42),kind:0,related_role:None,related:None});
    let mut bad=fields;
    bad[3]=num(9);
    send_string_image(&mut state,bad);
    assert!(state.malformed);

    let mut state=statement();
    let mut bad=fields;
    bad[6]=num(42);
    send_string_image(&mut state,bad);
    assert!(state.malformed);
}

fn send_address(state:&mut Collector,fields:[WireField;11]) {
    unsafe {collect((state as *mut Collector).cast(),122,fields.as_ptr(),fields.len(),0);}
}

#[test]
fn symbolic_addresses_preserve_signed_offsets_and_all_owners() {
    let mut state=statement();
    let kind=native_variant_kind(7);
    state.il.expressions[0].kind=kind;
    state.seen.types.insert(TypeId(42));
    state.seen.symbols.insert(SymbolId(17));
    state.il.control_expressions.push(ControlExpression{
        function:"f".into(),statement_path:"s".into(),role:1,path:"0".into(),
        parent:None,kind,operator:None,type_id:Some(TypeId(42)),symbol_id:None,
    });
    state.il.initializer_expressions.push(InitializerExpression{
        owner:SymbolId(9),path:"0".into(),parent:None,kind,
        operator:None,type_id:Some(TypeId(42)),symbol_id:None,
    });
    state.il.constructor_initializer_expressions.push(ConstructorInitializerExpression{
        routine:SymbolId(9),position:2,path:"0".into(),parent:None,kind,
        operator:None,type_id:Some(TypeId(42)),symbol_id:None,
    });
    for (context,owner,position) in [(0,absent(),0),(1,absent(),1),(2,num(9),0),(3,num(9),2)] {
        let offset=if context==3 {0i64} else {-17i64};
        let flags=if context==3 {1} else {6};
        send_address(&mut state,[num(context),if context<2 {text("f")} else {absent()},
            if context<2 {text("s")} else {absent()},owner,num(position),
            text("0"),num(42),num(17),num(kind),
            WireField{tag:wire_tags::SIGNED,value:offset as u64,..num(0)},num(flags)]);
        assert!(!state.malformed);
    }
    assert_eq!(state.il.native_expression_addresses.len(),4);
    for record in &state.il.native_expression_addresses[..3] {
        assert_eq!((record.offset,record.flags,record.target),(-17,6,SymbolId(17)));
    }
    assert_eq!((state.il.native_expression_addresses[3].offset,
        state.il.native_expression_addresses[3].flags),(0,1));
}

#[test]
fn symbolic_address_decoder_rejects_invalid_records() {
    let kind=native_variant_kind(7);
    let setup=|| {
        let mut state=statement();
        state.il.expressions[0].kind=kind;
        state.seen.types.insert(TypeId(42));
        state.seen.symbols.insert(SymbolId(17));
        state
    };
    let fields=[num(0),text("f"),text("s"),absent(),num(0),text("0"),
        num(42),num(17),num(kind),WireField{tag:wire_tags::SIGNED,value:8,..num(0)},num(0)];
    for (index,value) in [(6,num(43)),(7,num(18)),(10,num(8)),(10,num(1)),
        (9,num(8)),(3,num(9)),(5,text("wrong"))] {
        let mut state=setup();
        let mut bad=fields;
        bad[index]=value;
        send_address(&mut state,bad);
        assert!(state.malformed);
    }
    let mut state=setup();
    send_address(&mut state,fields);
    assert!(!state.malformed);
    send_address(&mut state,fields);
    assert!(state.malformed);
}

#[test]
fn retained_c_expression_and_initializer_kinds_have_distinct_semantic_ids() {
    let mut semantics:Vec<u32>=(10..=16)
        .map(|semantic_id| {
            (0..4096).find(|&kind| graph::native_expression_kind(kind)==semantic_id)
                .unwrap_or_else(|| panic!("missing native expression semantic id {semantic_id}"))
        }).collect();
    assert_eq!(semantics.len(),7);
    semantics.sort_unstable();
    semantics.dedup();
    assert_eq!(semantics.len(),7);
    let raw_sizeof=graph::native_expression_kind(
        (0..4096).find(|&k| graph::native_expression_kind(k)==7).unwrap());
    assert_ne!(raw_sizeof,0);
    let mut dynamic:Vec<u32>=(1..=8)
        .map(|semantic_id| (0..256)
            .find(|&kind| graph::native_initializer_kind(kind)==semantic_id)
            .unwrap_or_else(|| panic!("missing dynamic-init semantic id {semantic_id}")))
        .collect();
    dynamic.sort_unstable();
    dynamic.dedup();
    assert_eq!(dynamic.len(),8);
}

#[test]
fn retained_empty_statement_has_distinct_stable_kind() {
    let mut raw:Vec<u32>=(1..=22)
        .map(|semantic_id| {
            (0..4096).find(|&kind| graph::native_statement_kind(kind)==semantic_id)
                .unwrap_or_else(|| panic!("missing native statement semantic id {semantic_id}"))
        }).collect();
    assert_eq!(raw.len(),22);
    raw.sort_unstable();
    raw.dedup();
    assert_eq!(raw.len(),22);
    let empty=(0..4096).find(|&kind| graph::native_statement_kind(kind)==22)
        .expect("native empty statement kind");
    assert_ne!(empty,0);
    assert_eq!(graph::native_statement_kind(255),0,
        "unmapped statement kinds must remain zero");
}

#[test]
fn retained_builtin_operation_kinds_include_supported_vector_forms() {
    let raw:Vec<u32>=(1..=5).map(|semantic_id| {
        (0..256).find(|&kind| graph::native_builtin_operation_kind(kind)==semantic_id)
            .unwrap_or_else(|| panic!("missing native builtin semantic id {semantic_id}"))
    }).collect();
    let mut unique=raw.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(),5);
    assert_eq!(graph::native_builtin_operation_kind(raw[1]),2,"offsetof");
    assert_eq!(graph::native_builtin_operation_kind(raw[2]),3,"shuffle");
    assert_eq!(graph::native_builtin_operation_kind(raw[3]),4,"shufflevector");
    assert_eq!(graph::native_builtin_operation_kind(raw[4]),5,"convertvector");
}

#[test]
fn size_family_kinds_have_distinct_semantic_ids() {
    // enk_sizeof/enk_datasizeof/enk_alignof share variant family 4, but
    // the expression-kind normalization must keep them distinct (7/8/9)
    // so a consumer can never substitute one layout quantity for another.
    let kinds:Vec<u32>=(0..4096)
        .filter(|&kind| graph::native_expression_variant_family(kind)==4)
        .collect();
    assert_eq!(kinds.len(),3);
    let mut semantics:Vec<u32>=kinds
        .iter()
        .map(|&kind| graph::native_expression_kind(kind))
        .collect();
    semantics.sort_unstable();
    assert_eq!(semantics,vec![7,8,9]);
}
