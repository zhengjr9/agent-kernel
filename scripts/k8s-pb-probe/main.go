// k8s-pb-probe：用真正的 client-go（v0.35.0）按 protobuf 和 akd 说话，检查 pbx.rs 的编码
// （scripts/k8s-machinery-test.sh 调它）。用法：k8s-pb-probe http://主机:端口
//
// - apiextensions.k8s.io/v1：typed 客户端（ContentType protobuf）建、读、列、watch、删 CRD，
//   schema 里的 enum / default / items 数组 / additionalProperties: false / x-kubernetes-validations 都往返；
// - apiregistration.k8s.io/v1：typed 客户端建、读、列、删 APIService；
// - 自定义资源：只收 protobuf 时 406 NotAcceptable（protobuf 的 Status，client-go 解得出），
//   `protobuf, */*` 也是 406（和 kube-apiserver 一样，协商只看第一项），JSON 照常；protobuf 的请求体 400；
// - Table：`application/vnd.kubernetes.protobuf;as=Table` 不能用（只有它时 406，后面有 JSON 时回对象本身）；
// - metadata 客户端（PartialObjectMetadataList，protobuf）。
package main

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"strings"
	"time"

	apiextv1 "k8s.io/apiextensions-apiserver/pkg/apis/apiextensions/v1"
	apiext "k8s.io/apiextensions-apiserver/pkg/client/clientset/clientset"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/runtime/schema"
	"k8s.io/apimachinery/pkg/watch"
	"k8s.io/client-go/kubernetes"
	"k8s.io/client-go/metadata"
	"k8s.io/client-go/rest"
	aggv1 "k8s.io/kube-aggregator/pkg/apis/apiregistration/v1"
	agg "k8s.io/kube-aggregator/pkg/client/clientset_generated/clientset"
)

const pb = "application/vnd.kubernetes.protobuf"

var failed bool

func check(ok bool, what string, detail ...any) {
	if ok {
		fmt.Printf("  PASS %s\n", what)
		return
	}
	fmt.Printf("  FAIL %s %v\n", what, detail)
	failed = true
}

func must(err error, what string) {
	if err != nil {
		fmt.Printf("  FAIL %s: %v\n", what, err)
		os.Exit(1)
	}
}

func cfg(host string) *rest.Config {
	return &rest.Config{
		Host:          host,
		ContentConfig: rest.ContentConfig{ContentType: pb, AcceptContentTypes: pb},
		Timeout:       20 * time.Second,
	}
}

func main() {
	host := os.Args[1]
	ctx := context.Background()
	c := cfg(host)

	// ---- CRD
	ext, err := apiext.NewForConfig(c)
	must(err, "apiextensions client")
	min := 1.0
	crd := &apiextv1.CustomResourceDefinition{
		ObjectMeta: metav1.ObjectMeta{Name: "gadgets.pb.test", Labels: map[string]string{"via": "protobuf"}},
		Spec: apiextv1.CustomResourceDefinitionSpec{
			Group: "pb.test",
			Names: apiextv1.CustomResourceDefinitionNames{Plural: "gadgets", Singular: "gadget", Kind: "Gadget", ListKind: "GadgetList"},
			Scope: apiextv1.NamespaceScoped,
			Versions: []apiextv1.CustomResourceDefinitionVersion{{
				Name: "v1", Served: true, Storage: true,
				Schema: &apiextv1.CustomResourceValidation{OpenAPIV3Schema: &apiextv1.JSONSchemaProps{
					Type: "object",
					Properties: map[string]apiextv1.JSONSchemaProps{
						"spec": {
							Type:     "object",
							Required: []string{"color"},
							Properties: map[string]apiextv1.JSONSchemaProps{
								"color": {Type: "string", Enum: []apiextv1.JSON{{Raw: []byte(`"red"`)}, {Raw: []byte(`"blue"`)}}, Default: &apiextv1.JSON{Raw: []byte(`"red"`)}},
								"size":  {Type: "integer", Minimum: &min},
								"tags":  {Type: "array", Items: &apiextv1.JSONSchemaPropsOrArray{Schema: &apiextv1.JSONSchemaProps{Type: "string"}}},
								"free":  {Type: "object", AdditionalProperties: &apiextv1.JSONSchemaPropsOrBool{Allows: true, Schema: &apiextv1.JSONSchemaProps{Type: "string"}}},
							},
							XValidations: apiextv1.ValidationRules{{Rule: "self.color != 'green'", Message: "no green"}},
						},
					},
				}},
				Subresources: &apiextv1.CustomResourceSubresources{Status: &apiextv1.CustomResourceSubresourceStatus{}},
				AdditionalPrinterColumns: []apiextv1.CustomResourceColumnDefinition{{Name: "Color", Type: "string", JSONPath: ".spec.color"}},
			}},
		},
	}
	got, err := ext.ApiextensionsV1().CustomResourceDefinitions().Create(ctx, crd, metav1.CreateOptions{})
	must(err, "create a CRD with a protobuf body")
	check(got.Name == "gadgets.pb.test" && got.UID != "" && got.Labels["via"] == "protobuf", "client-go creates a CRD with a protobuf body and decodes the protobuf answer", got.Name, got.UID)
	var est bool
	for i := 0; i < 50 && !est; i++ {
		g, err := ext.ApiextensionsV1().CustomResourceDefinitions().Get(ctx, "gadgets.pb.test", metav1.GetOptions{})
		must(err, "get the CRD")
		for _, cd := range g.Status.Conditions {
			est = est || (cd.Type == apiextv1.Established && cd.Status == apiextv1.ConditionTrue)
		}
		got = g
		time.Sleep(100 * time.Millisecond)
	}
	check(est, "the CRD read back over protobuf is Established (status.conditions with times)")
	sp := got.Spec.Versions[0].Schema.OpenAPIV3Schema.Properties["spec"]
	col := sp.Properties["color"]
	check(len(col.Enum) == 2 && string(col.Enum[1].Raw) == `"blue"` && col.Default != nil && string(col.Default.Raw) == `"red"`, "enum and default (apiextensions JSON) round-trip", col.Enum, col.Default)
	check(sp.Properties["tags"].Items != nil && sp.Properties["tags"].Items.Schema != nil && sp.Properties["tags"].Items.Schema.Type == "string", "items (JSONSchemaPropsOrArray) round-trips")
	fr := sp.Properties["free"].AdditionalProperties
	check(fr != nil && fr.Allows && fr.Schema != nil && fr.Schema.Type == "string", "additionalProperties (JSONSchemaPropsOrBool) round-trips", fr)
	check(len(sp.XValidations) == 1 && sp.XValidations[0].Rule == "self.color != 'green'", "x-kubernetes-validations round-trip", sp.XValidations)
	check(*sp.Properties["size"].Minimum == 1 && len(sp.Required) == 1, "minimum and required round-trip")
	check(got.Spec.Versions[0].Subresources != nil && got.Spec.Versions[0].Subresources.Status != nil, "the empty status subresource message round-trips")
	list, err := ext.ApiextensionsV1().CustomResourceDefinitions().List(ctx, metav1.ListOptions{LabelSelector: "via=protobuf"})
	must(err, "list CRDs")
	check(len(list.Items) == 1 && list.ResourceVersion != "", "a protobuf CustomResourceDefinitionList", len(list.Items))
	w, err := ext.ApiextensionsV1().CustomResourceDefinitions().Watch(ctx, metav1.ListOptions{ResourceVersion: list.ResourceVersion, FieldSelector: "metadata.name=gadgets.pb.test"})
	must(err, "watch CRDs")
	got.Labels["touched"] = "yes"
	_, err = ext.ApiextensionsV1().CustomResourceDefinitions().Update(ctx, got, metav1.UpdateOptions{})
	must(err, "update the CRD with a protobuf body")
	select {
	case ev := <-w.ResultChan():
		o, _ := ev.Object.(*apiextv1.CustomResourceDefinition)
		check(ev.Type == watch.Modified && o != nil && o.Labels["touched"] == "yes", "a protobuf watch event for the CRD", ev.Type)
	case <-time.After(10 * time.Second):
		check(false, "a protobuf watch event for the CRD (timeout)")
	}
	w.Stop()

	// ---- 自定义资源：只有 JSON
	raw := func(accept string) (int, string, string) {
		rc := kubernetes.NewForConfigOrDie(c).CoreV1().RESTClient()
		r := rc.Get().AbsPath("/apis/pb.test/v1/namespaces/default/gadgets").SetHeader("Accept", accept).Do(ctx)
		var code int
		r.StatusCode(&code)
		body, _ := r.Raw()
		err := r.Error()
		ct := ""
		r.ContentType(&ct)
		if err != nil {
			if se, ok := err.(apierrors.APIStatus); ok {
				st := se.Status()
				return code, ct, fmt.Sprintf("%s %d %s", st.Reason, st.Code, st.Message)
			}
			return code, ct, err.Error()
		}
		return code, ct, string(body)
	}
	time.Sleep(300 * time.Millisecond)
	code, ct, msg := raw(pb)
	check(code == 406 && ct == pb && strings.Contains(msg, "NotAcceptable 406 object *unstructured.UnstructuredList does not implement the protobuf marshalling interface"), "a custom resource list accepted only as protobuf: 406 NotAcceptable as a protobuf Status", code, ct, msg)
	code, _, msg = raw(pb + ", */*")
	check(code == 406 && strings.Contains(msg, "NotAcceptable"), "protobuf before */* is still 406 for a custom resource (the first acceptable media type wins)", code, msg)
	code, ct, msg = raw("application/json, " + pb)
	check(code == 200 && strings.HasPrefix(ct, "application/json") && strings.Contains(msg, `"GadgetList"`), "JSON first: the custom resource list as JSON", code, ct)
	// protobuf 的请求体
	rcj := kubernetes.NewForConfigOrDie(c).CoreV1().RESTClient()
	u := runtime.Unknown{TypeMeta: runtime.TypeMeta{APIVersion: "pb.test/v1", Kind: "Gadget"}, Raw: []byte{0x0a, 0x00}}
	ub, err := u.Marshal()
	must(err, "marshal runtime.Unknown")
	pbody := append([]byte("k8s\x00"), ub...)
	res := rcj.Post().AbsPath("/apis/pb.test/v1/namespaces/default/gadgets").SetHeader("Content-Type", pb).Body(pbody).Do(ctx)
	err = res.Error()
	check(apierrors.IsBadRequest(err) && strings.Contains(err.Error(), "cannot be handled as a Gadget"), "a protobuf request body for a custom resource: 400 BadRequest", err)

	// ---- Table：没有 protobuf
	core := kubernetes.NewForConfigOrDie(c).CoreV1().RESTClient()
	tget := func(accept string) (int, string, string) {
		r := core.Get().AbsPath("/api/v1/namespaces/default/configmaps").SetHeader("Accept", accept).Do(ctx)
		var code int
		r.StatusCode(&code)
		body, _ := r.Raw()
		ct := ""
		r.ContentType(&ct)
		return code, ct, string(body)
	}
	code, _, _ = tget(pb + ";as=Table;v=v1;g=meta.k8s.io")
	check(code == 406, "a Table accepted only as protobuf: 406 (Kubernetes has no protobuf Table)", code)
	code, ct, body := tget(pb + ";as=Table;v=v1;g=meta.k8s.io, application/json")
	check(code == 200 && strings.HasPrefix(ct, "application/json") && strings.Contains(body, `"ConfigMapList"`) && !strings.Contains(body, `"Table"`), "protobuf Table then JSON: the plain list as JSON", code, ct)
	code, ct, body = tget("application/json;as=Table;v=v1;g=meta.k8s.io, " + pb)
	var tj map[string]any
	_ = json.Unmarshal([]byte(body), &tj)
	check(code == 200 && tj["kind"] == "Table", "a JSON Table first: the Table", code, ct)

	// ---- metadata 客户端（PartialObjectMetadataList，protobuf）
	mc, err := metadata.NewForConfig(c)
	must(err, "metadata client")
	ml, err := mc.Resource(schema.GroupVersionResource{Group: "apiextensions.k8s.io", Version: "v1", Resource: "customresourcedefinitions"}).List(ctx, metav1.ListOptions{LabelSelector: "via=protobuf"})
	check(err == nil && len(ml.Items) == 1 && ml.Items[0].Name == "gadgets.pb.test" && ml.Items[0].Labels["touched"] == "yes", "the metadata client lists PartialObjectMetadata over protobuf", err)
	mo, err := mc.Resource(schema.GroupVersionResource{Version: "v1", Resource: "namespaces"}).Get(ctx, "default", metav1.GetOptions{})
	check(err == nil && mo.Name == "default" && mo.UID != "", "the metadata client gets one PartialObjectMetadata over protobuf", err)
	mw, err := mc.Resource(schema.GroupVersionResource{Group: "apiextensions.k8s.io", Version: "v1", Resource: "customresourcedefinitions"}).Watch(ctx, metav1.ListOptions{ResourceVersion: ml.ResourceVersion})
	must(err, "metadata watch")
	g2, err := ext.ApiextensionsV1().CustomResourceDefinitions().Get(ctx, "gadgets.pb.test", metav1.GetOptions{})
	must(err, "get the CRD again")
	g2.Labels["again"] = "yes"
	_, err = ext.ApiextensionsV1().CustomResourceDefinitions().Update(ctx, g2, metav1.UpdateOptions{})
	must(err, "update the CRD again")
	select {
	case ev := <-mw.ResultChan():
		o, ok := ev.Object.(*metav1.PartialObjectMetadata)
		check(ok && ev.Type == watch.Modified && o.Labels["again"] == "yes", "a metadata watch event (PartialObjectMetadata over protobuf)", ev.Type, ev.Object)
	case <-time.After(10 * time.Second):
		check(false, "a metadata watch event (timeout)")
	}
	mw.Stop()
	// 自定义资源的元数据：kube-apiserver 能用 protobuf 回 PartialObjectMetadataList
	gl, err := mc.Resource(schema.GroupVersionResource{Group: "pb.test", Version: "v1", Resource: "gadgets"}).Namespace("default").List(ctx, metav1.ListOptions{})
	check(err == nil && gl != nil, "the metadata client lists custom resources (PartialObjectMetadataList over protobuf)", err)

	// ---- APIService
	ag, err := agg.NewForConfig(c)
	must(err, "aggregator client")
	svc := &aggv1.APIService{
		ObjectMeta: metav1.ObjectMeta{Name: "v1.local.pb.test"},
		Spec:       aggv1.APIServiceSpec{Group: "local.pb.test", Version: "v1", GroupPriorityMinimum: 1000, VersionPriority: 15},
	}
	as, err := ag.ApiregistrationV1().APIServices().Create(ctx, svc, metav1.CreateOptions{})
	check(err == nil && as.Name == "v1.local.pb.test" && as.Spec.GroupPriorityMinimum == 1000, "client-go creates an APIService with a protobuf body", err)
	var avail bool
	for i := 0; i < 50 && !avail; i++ {
		g, err := ag.ApiregistrationV1().APIServices().Get(ctx, "v1.local.pb.test", metav1.GetOptions{})
		if err == nil {
			for _, cd := range g.Status.Conditions {
				avail = avail || (cd.Type == aggv1.Available && cd.Status == aggv1.ConditionTrue)
			}
		}
		time.Sleep(100 * time.Millisecond)
	}
	check(avail, "the APIService read back over protobuf is Available")
	al, err := ag.ApiregistrationV1().APIServices().List(ctx, metav1.ListOptions{})
	found := false
	if err == nil {
		for _, a := range al.Items {
			found = found || a.Name == "v1.local.pb.test"
		}
	}
	check(found, "a protobuf APIServiceList", err)
	must(ag.ApiregistrationV1().APIServices().Delete(ctx, "v1.local.pb.test", metav1.DeleteOptions{}), "delete the APIService")
	must(ext.ApiextensionsV1().CustomResourceDefinitions().Delete(ctx, "gadgets.pb.test", metav1.DeleteOptions{}), "delete the CRD")
	if failed {
		os.Exit(1)
	}
	fmt.Println("  PASS client-go protobuf probe done")
}
