package com.github.egui_mobile;

import java.math.BigInteger;
import java.util.regex.*;
import org.json.*;

/** Which build of a catalog app is offered here, and whether it updates the installed one. */
final class StoreVersions {
    private static final String NUMBER="(0|[1-9][0-9]*)",PRE="(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)",BUILD="[0-9A-Za-z-]+";
    private static final Pattern SEMVER=Pattern.compile(NUMBER+"\\."+NUMBER+"\\."+NUMBER
        +"(?:-("+PRE+"(?:\\."+PRE+")*))?(?:\\+"+BUILD+"(?:\\."+BUILD+")*)?");

    /** The published build, or the beta when config "betas" lists the app and it is newer; null when neither. */
    static JSONObject offered(JSONObject app,JSONObject config) {
        JSONObject latest=app.optJSONObject("latest"),set=app.optJSONObject("beta");
        JSONObject beta=set==null?null:set.optJSONObject("apk");
        if(beta==null || !takesBetas(config,app.optString("slug")))return latest;
        return latest==null || newer(beta,latest.optLong("version_code"),latest.optString("version_name"))?beta:latest;
    }
    private static boolean takesBetas(JSONObject config,String slug) {
        JSONArray betas=config.optJSONArray("betas");
        for(int i=0;betas!=null && i<betas.length();i++)if(slug.equals(betas.optString(i)))return true;
        return false;
    }
    static boolean newer(JSONObject build,long code,String name) {
        return newer(build.optLong("version_code"),build.optString("version_name"),code,name);
    }
    /** By versionCode, then by version name when either is a beta. Same rule as the store's catalog.rs. */
    static boolean newer(long code,String name,long thanCode,String thanName) {
        if(code!=thanCode)return code>thanCode;
        Matcher a=SEMVER.matcher(name==null?"":name),b=SEMVER.matcher(thanName==null?"":thanName);
        if(!a.matches() || !b.matches() || (a.group(4)==null && b.group(4)==null))return false;
        for(int i=1;i<=3;i++)if(new BigInteger(a.group(i)).bitLength()>64 || new BigInteger(b.group(i)).bitLength()>64)return false;
        for(int i=1;i<=3;i++){int c=new BigInteger(a.group(i)).compareTo(new BigInteger(b.group(i)));if(c!=0)return c>0;}
        if(a.group(4)==null || b.group(4)==null)return a.group(4)==null;
        String[] x=a.group(4).split("\\."),y=b.group(4).split("\\.");
        for(int i=0;i<Math.min(x.length,y.length);i++){int c=compare(x[i],y[i]);if(c!=0)return c>0;}
        return x.length>y.length;
    }
    private static int compare(String a,String b) {
        boolean x=a.matches("[0-9]+"),y=b.matches("[0-9]+");
        if(x && y)return new BigInteger(a).compareTo(new BigInteger(b));
        return x?-1:y?1:a.compareTo(b);
    }
}
